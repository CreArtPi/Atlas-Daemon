use std::sync::{Arc, Mutex};

use atlas_core::event::events;
use atlas_core::event::{
    DispatchReport, Event, EventBus, EventError, EventPayload, Info, InfoSource,
};

fn rec(log: &Arc<Mutex<Vec<i32>>>, value: i32) -> atlas_core::event::Handler {
    let log = Arc::clone(log);
    Arc::new(move |_event: &Event| {
        log.lock().unwrap().push(value);
    })
}

#[test]
fn listeners_run_in_priority_ascending_order() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    bus.register(events::SERVER_STARTUP, Some(2000), None, rec(&log, 2000))
        .unwrap();
    bus.register(events::SERVER_STARTUP, Some(1000), None, rec(&log, 1000))
        .unwrap();
    bus.register(events::SERVER_STARTUP, Some(500), None, rec(&log, 500))
        .unwrap();
    bus.register(events::SERVER_STARTUP, Some(1000), None, rec(&log, 1001))
        .unwrap();

    let report = bus.dispatch(&Event::new(events::SERVER_STARTUP, EventPayload::None));

    assert_eq!(
        report,
        DispatchReport {
            delivered: 4,
            failed: 0,
            cancelled: false,
            ..DispatchReport::default()
        }
    );
    assert_eq!(*log.lock().unwrap(), vec![500, 1000, 1001, 2000]);
}

#[test]
fn default_priority_is_1000() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let high = bus
        .register(events::GENERAL_INFO, Some(1500), None, rec(&log, 1500))
        .unwrap();
    let default = bus
        .register(events::GENERAL_INFO, None, None, rec(&log, 1000))
        .unwrap();
    let ids = bus.listener_ids(events::GENERAL_INFO);
    assert_eq!(ids.len(), 2);
    // 默认 1000 的监听器先于 1500 的监听器，即使它注册得更晚。
    assert_eq!(ids, vec![default, high]);
}

#[test]
fn blocking_events_are_flagged_and_wait_for_all_listeners() {
    for name in [
        events::SERVER_START_PRE,
        events::SERVER_STOP,
        events::MCDR_STOP,
    ] {
        assert!(events::is_blocking(name), "{name} should be blocking");
        assert!(Event::new(name, EventPayload::None).is_blocking());
    }
    assert!(!events::is_blocking(events::SERVER_START));

    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    for i in 0..3 {
        bus.register(events::SERVER_STOP, None, None, rec(&log, i))
            .unwrap();
    }
    let report = bus.dispatch_blocking(&Event::new(events::SERVER_STOP, EventPayload::None));
    assert_eq!(report.delivered, 3);
    assert_eq!(log.lock().unwrap().len(), 3);
}

#[test]
fn panicking_listener_is_isolated_and_recorded() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    bus.register(
        events::GENERAL_INFO,
        Some(1),
        Some("bad_plugin"),
        Arc::new(|_| panic!("boom")),
    )
    .unwrap();
    let log2 = Arc::clone(&log);
    bus.register(
        events::GENERAL_INFO,
        Some(2),
        Some("good_plugin"),
        Arc::new(move |_| log2.lock().unwrap().push(7)),
    )
    .unwrap();

    let report = bus.dispatch(&Event::new(events::GENERAL_INFO, EventPayload::None));
    assert_eq!(
        report,
        DispatchReport {
            delivered: 2,
            failed: 1,
            cancelled: false,
            ..DispatchReport::default()
        }
    );
    assert_eq!(*log.lock().unwrap(), vec![7]);

    let errors = bus.take_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, events::GENERAL_INFO);
    assert_eq!(errors[0].owner.as_deref(), Some("bad_plugin"));
    assert!(bus.pending_errors().is_empty());
}

#[test]
fn unregister_owner_removes_only_that_plugins_listeners() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    bus.register(events::GENERAL_INFO, None, Some("plugin_a"), rec(&log, 1))
        .unwrap();
    bus.register(events::GENERAL_INFO, None, Some("plugin_a"), rec(&log, 2))
        .unwrap();
    bus.register(events::GENERAL_INFO, None, Some("plugin_b"), rec(&log, 3))
        .unwrap();
    bus.register(events::USER_INFO, None, Some("plugin_a"), rec(&log, 4))
        .unwrap();

    assert_eq!(bus.unregister_owner("plugin_a"), 3);
    assert_eq!(bus.listener_count(events::GENERAL_INFO), 1);
    assert_eq!(bus.listener_count(events::USER_INFO), 0);

    bus.dispatch(&Event::new(events::GENERAL_INFO, EventPayload::None));
    assert_eq!(*log.lock().unwrap(), vec![3]);
}

#[test]
fn unregister_single_listener_by_id() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let keep = bus
        .register(events::GENERAL_INFO, None, None, rec(&log, 1))
        .unwrap();
    let drop = bus
        .register(events::GENERAL_INFO, None, None, rec(&log, 2))
        .unwrap();
    assert!(bus.unregister(drop));
    assert!(!bus.unregister(drop));
    bus.dispatch(&Event::new(events::GENERAL_INFO, EventPayload::None));
    assert_eq!(*log.lock().unwrap(), vec![1]);
    assert_eq!(bus.listener_ids(events::GENERAL_INFO), vec![keep]);
}

#[test]
fn custom_event_cannot_reuse_builtin_id() {
    assert_eq!(
        Event::custom(events::SERVER_START_PRE, EventPayload::None).unwrap_err(),
        EventError::BuiltinConflict(events::SERVER_START_PRE.to_owned())
    );
    assert!(matches!(
        Event::custom("bad name", EventPayload::None),
        Err(EventError::InvalidName(_))
    ));
    let custom = Event::custom("myplugin.joined", EventPayload::Text("x".to_owned())).unwrap();
    assert!(!custom.is_blocking());
    assert!(!events::is_builtin(&custom.name));
}

#[test]
fn custom_event_is_dispatched_to_its_listeners() {
    let mut bus = EventBus::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    bus.register(
        "myplugin.custom",
        None,
        None,
        Arc::new(move |event| {
            if let EventPayload::Text(text) = &event.payload {
                seen2.lock().unwrap().push(text.clone());
            }
        }),
    )
    .unwrap();
    let event = Event::custom("myplugin.custom", EventPayload::Text("hello".to_owned())).unwrap();
    assert_eq!(bus.dispatch(&event).delivered, 1);
    assert_eq!(*seen.lock().unwrap(), vec!["hello".to_owned()]);
}

#[test]
fn info_payload_keeps_raw_and_source() {
    let info = Info::server("hello server").with_player("Alex");
    assert_eq!(info.source, InfoSource::Server);
    assert_eq!(info.raw, "hello server");
    assert_eq!(info.player.as_deref(), Some("Alex"));

    let info = Info::user("hello user");
    assert_eq!(info.source, InfoSource::User);
    assert_eq!(info.message, "hello user");
}

#[test]
fn builtin_event_table_is_complete() {
    assert_eq!(events::ALL.len(), 12);
    assert_eq!(events::BLOCKING.len(), 3);
    for name in events::ALL {
        assert!(events::is_builtin(name));
    }
    assert!(!events::is_builtin("myplugin.event"));
}

#[test]
fn fallback_listeners_receive_only_custom_events() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    bus.register(
        events::GENERAL_INFO,
        Some(1000),
        Some("named"),
        rec(&log, 1),
    )
    .unwrap();
    bus.register_fallback(Some(2000), Some("fallback"), rec(&log, 2));

    // 内置事件：只触发定向监听器（兜底不参与，避免重复分发）。
    bus.dispatch(&Event::new(events::GENERAL_INFO, EventPayload::None));
    assert_eq!(*log.lock().unwrap(), vec![1]);
    assert_eq!(bus.listener_count(events::GENERAL_INFO), 1);
    assert_eq!(bus.listener_ids(events::GENERAL_INFO).len(), 1);

    // 自定义事件：定向监听器（1500）+ 兜底（2000）都触发；无定向监听器时只触发兜底。
    log.lock().unwrap().clear();
    let custom = Event::custom("demo:hello", EventPayload::Text("hi".to_owned())).unwrap();
    bus.register("demo:hello", Some(1500), Some("named"), rec(&log, 3))
        .unwrap();
    bus.dispatch(&custom);
    assert_eq!(*log.lock().unwrap(), vec![3, 2]);
    assert_eq!(bus.listener_count("demo:hello"), 2);
    assert_eq!(bus.listener_ids("demo:hello").len(), 2);

    log.lock().unwrap().clear();
    let other = Event::custom("demo:other", EventPayload::None).unwrap();
    bus.dispatch(&other);
    assert_eq!(*log.lock().unwrap(), vec![2]);
    assert_eq!(bus.listener_count("demo:other"), 1);

    // 按 owner 注销同时移除定向与兜底监听器。
    assert_eq!(bus.unregister_owner("named"), 2);
    assert_eq!(bus.unregister_owner("fallback"), 1);
    assert_eq!(bus.listener_count("demo:hello"), 0);
    log.lock().unwrap().clear();
    bus.dispatch(&custom);
    bus.dispatch(&other);
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn cancelled_event_stops_later_listeners_and_modified_payload_is_visible() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));

    // 监听器 1：修改载荷并取消事件；监听器 2 不应执行；兜底监听器也不应执行。
    let first = Arc::clone(&log);
    bus.register(
        events::GENERAL_INFO,
        Some(100),
        Some("first"),
        Arc::new(move |event: &Event| {
            event.set_payload(EventPayload::Text("rewritten".to_owned()));
            event.cancel();
            first.lock().unwrap().push("first".to_owned());
        }),
    )
    .unwrap();
    let second = Arc::clone(&log);
    bus.register(
        events::GENERAL_INFO,
        Some(200),
        Some("second"),
        Arc::new(move |event: &Event| {
            second
                .lock()
                .unwrap()
                .push(format!("second:{}", event.is_cancelled()));
        }),
    )
    .unwrap();
    let fallback = Arc::clone(&log);
    bus.register_fallback(
        Some(300),
        Some("fallback"),
        Arc::new(move |_event: &Event| {
            fallback.lock().unwrap().push("fallback".to_owned());
        }),
    );

    let event = Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server("original")),
    );
    let report = bus.dispatch(&event);
    assert_eq!(report.delivered, 1, "取消后不应再执行后续监听器");
    assert!(report.cancelled);
    assert_eq!(*log.lock().unwrap(), vec!["first"]);
    assert!(event.is_cancelled());
    assert_eq!(
        event.effective_payload(),
        EventPayload::Text("rewritten".to_owned())
    );
    // 原始载荷保持构造值（覆盖载荷通过 effective_payload 读取）。
    assert_eq!(event.payload, EventPayload::Info(Info::server("original")));

    // 未取消事件：内置事件不触发兜底；定向监听器看到修改后的生效载荷。
    let mut bus = EventBus::new();
    let modified = Event::new(events::GENERAL_INFO, EventPayload::None);
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_first = Arc::clone(&seen);
    bus.register(
        events::GENERAL_INFO,
        Some(50),
        Some("modifier"),
        Arc::new(move |event: &Event| {
            event.set_payload(EventPayload::Text("patched".to_owned()));
            seen_first.lock().unwrap().push("modifier".to_owned());
        }),
    )
    .unwrap();
    let seen_second = Arc::clone(&seen);
    bus.register(
        events::GENERAL_INFO,
        Some(150),
        Some("reader"),
        Arc::new(move |event: &Event| {
            seen_second.lock().unwrap().push(format!(
                "reader:{}",
                match event.effective_payload() {
                    EventPayload::Text(text) => text,
                    _ => "other".to_owned(),
                }
            ));
        }),
    )
    .unwrap();
    let report = bus.dispatch(&modified);
    assert!(!report.cancelled);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["modifier".to_owned(), "reader:patched".to_owned()]
    );
}

#[test]
fn async_listener_is_awaited_on_blocking_event_and_modifies_payload() {
    use std::time::{Duration, Instant};
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let async_log = Arc::clone(&log);
    let event = Arc::new(Event::new(
        events::SERVER_STOP,
        EventPayload::Text("before".to_owned()),
    ));
    let async_event = Arc::clone(&event);
    bus.register_async(
        events::SERVER_STOP,
        Some(100),
        Some("py_async"),
        Arc::new(move |ev: &Event| {
            // 异步监听器慢于后续同步监听器：若未等待，后续监听器会看到旧载荷/顺序错误。
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(ev.name, events::SERVER_STOP);
            ev.set_payload(EventPayload::Text("after-async".to_owned()));
            async_log.lock().unwrap().push(100);
        }),
    )
    .unwrap();
    let sync_log = Arc::clone(&log);
    let sync_event = Arc::clone(&event);
    bus.register(
        events::SERVER_STOP,
        Some(200),
        Some("sync_after"),
        Arc::new(move |ev: &Event| {
            assert_eq!(
                ev.effective_payload(),
                EventPayload::Text("after-async".to_owned()),
                "阻塞型事件必须等待异步监听器完成后再执行后续监听器"
            );
            let _ = &sync_event;
            sync_log.lock().unwrap().push(200);
        }),
    )
    .unwrap();

    let started = Instant::now();
    let report = bus.dispatch_blocking(&event);
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "dispatch_blocking 应等待异步监听器：{:?}",
        started.elapsed()
    );
    assert_eq!(*log.lock().unwrap(), vec![100, 200]);
    assert_eq!(report.delivered, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(report.cancelled, false);
    assert_eq!(report.async_started, 1);
    assert_eq!(report.async_awaited, 1);
    assert_eq!(report.async_pending, 0);
    assert_eq!(bus.async_listener_count(events::SERVER_STOP), 1);
    assert!(bus.pending_errors().is_empty());

    // 直接 dispatch 阻塞型事件名（不显式调用 dispatch_blocking）同样等待异步监听器。
    let mut bus2 = EventBus::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let o1 = Arc::clone(&order);
    bus2.register_async(
        events::SERVER_START_PRE,
        Some(100),
        None,
        Arc::new(move |_ev: &Event| {
            std::thread::sleep(Duration::from_millis(40));
            o1.lock().unwrap().push("async");
        }),
    )
    .unwrap();
    let o2 = Arc::clone(&order);
    bus2.register(
        events::SERVER_START_PRE,
        Some(200),
        None,
        Arc::new(move |_ev: &Event| o2.lock().unwrap().push("sync")),
    )
    .unwrap();
    let started = Instant::now();
    let report = bus2.dispatch(&Event::new(events::SERVER_START_PRE, EventPayload::None));
    assert!(
        started.elapsed() >= Duration::from_millis(30),
        "阻塞型事件经 dispatch 也应等待异步监听器"
    );
    assert_eq!(*order.lock().unwrap(), vec!["async", "sync"]);
    assert_eq!(report.async_awaited, 1);
    assert_eq!(report.async_pending, 0);
}

#[test]
fn async_listener_on_blocking_event_can_cancel_subsequent_listeners() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let async_event = Arc::new(Event::new(events::MCDR_STOP, EventPayload::None));
    let ev = Arc::clone(&async_event);
    bus.register_async(
        events::MCDR_STOP,
        Some(100),
        Some("py_async"),
        Arc::new(move |event: &Event| {
            std::thread::sleep(std::time::Duration::from_millis(30));
            event.cancel();
            let _ = &ev;
            let _ = event;
        }),
    )
    .unwrap();
    let log2 = Arc::clone(&log);
    bus.register(
        events::MCDR_STOP,
        Some(200),
        Some("sync_after"),
        Arc::new(move |_| log2.lock().unwrap().push(200)),
    )
    .unwrap();
    let report = bus.dispatch_blocking(&async_event);
    assert!(report.cancelled, "异步监听器的全局取消应在等待完成后生效");
    assert_eq!(report.delivered, 1, "被取消的后续监听器不计入触达");
    assert_eq!(report.async_awaited, 1);
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn async_listener_on_non_blocking_event_is_fire_and_forget() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let mut bus = EventBus::new();
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    bus.register_async(
        events::GENERAL_INFO,
        Some(100),
        Some("py_async"),
        Arc::new(move |_event: &Event| {
            std::thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::SeqCst);
        }),
    )
    .unwrap();
    let started = Instant::now();
    let report = bus.dispatch(&Event::new(events::GENERAL_INFO, EventPayload::None));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "非阻塞事件不应等待异步监听器（耗时 {:?}）",
        elapsed
    );
    assert_eq!(report.delivered, 1);
    assert_eq!(report.async_started, 1);
    assert_eq!(report.async_awaited, 0);
    assert_eq!(report.async_pending, 1);
    assert_eq!(report.failed, 0);
    assert!(!done.load(Ordering::SeqCst), "异步监听器应尚未完成");
    // 后台线程最终完成。
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(done.load(Ordering::SeqCst), "异步监听器最终应执行");
}

#[test]
fn async_listener_panic_is_isolated_and_recorded() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    bus.register_async(
        events::SERVER_STOP,
        Some(100),
        Some("bad_async"),
        Arc::new(|_event: &Event| panic!("async boom")),
    )
    .unwrap();
    let log2 = Arc::clone(&log);
    bus.register(
        events::SERVER_STOP,
        Some(200),
        Some("good_sync"),
        Arc::new(move |_| log2.lock().unwrap().push(7)),
    )
    .unwrap();
    let report = bus.dispatch_blocking(&Event::new(events::SERVER_STOP, EventPayload::None));
    assert_eq!(report.delivered, 2);
    assert_eq!(report.failed, 1, "被等待的异步监听器 panic 计入 failed");
    assert_eq!(report.async_awaited, 1);
    assert_eq!(*log.lock().unwrap(), vec![7], "其他监听器不受影响");
    let errors = bus.take_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].event, events::SERVER_STOP);
    assert_eq!(errors[0].owner.as_deref(), Some("bad_async"));
    assert_eq!(errors[0].message, "async listener panicked");
    assert!(bus.pending_errors().is_empty());

    // 非阻塞事件：异步 panic 仍在后台记录，可通过 pending_errors/take_errors 观察。
    let mut bus2 = EventBus::new();
    bus2.register_async(
        events::GENERAL_INFO,
        None,
        Some("bad_async2"),
        Arc::new(|_event: &Event| panic!("async boom 2")),
    )
    .unwrap();
    let report = bus2.dispatch(&Event::new(events::GENERAL_INFO, EventPayload::None));
    assert_eq!(report.async_pending, 1);
    assert_eq!(
        report.failed, 0,
        "fire-and-forget 时无法在返回前计入 failed"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while bus2.pending_errors().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let errors = bus2.take_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].owner.as_deref(), Some("bad_async2"));
    assert_eq!(errors[0].message, "async listener panicked");
}

#[test]
fn async_fallback_listener_is_awaited_and_removed_with_owner() {
    let mut bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let l1 = Arc::clone(&log);
    bus.register_fallback_async(
        Some(10),
        Some("py_ext"),
        Arc::new(move |event: &Event| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            l1.lock().unwrap().push(format!("fallback:{}", event.name));
        }),
    );
    let l2 = Arc::clone(&log);
    bus.register_async(
        "myplugin.custom",
        Some(20),
        Some("py_ext"),
        Arc::new(move |event: &Event| {
            l2.lock().unwrap().push(format!("named:{}", event.name));
        }),
    )
    .unwrap();
    assert_eq!(bus.async_listener_count("myplugin.custom"), 2);
    let event = Event::custom("myplugin.custom", EventPayload::Text("x".to_owned())).unwrap();
    // 显式 dispatch_blocking：强制等待异步兜底/定向监听器（即使事件本身非阻塞）。
    let report = bus.dispatch_blocking(&event);
    assert_eq!(report.delivered, 2);
    assert_eq!(report.async_started, 2);
    assert_eq!(report.async_awaited, 2);
    assert_eq!(
        *log.lock().unwrap(),
        vec!["fallback:myplugin.custom", "named:myplugin.custom"]
    );
    // 按 owner 批量注销（含异步兜底监听器）。
    assert_eq!(bus.unregister_owner("py_ext"), 2);
    assert_eq!(bus.async_listener_count("myplugin.custom"), 0);
    let report = bus.dispatch_blocking(&event);
    assert_eq!(report.delivered, 0);
    assert_eq!(report.async_started, 0);
    // 空/含空白事件名仍拒绝。
    assert!(matches!(
        bus.register_async("bad name", None, None, Arc::new(|_: &Event| {})),
        Err(EventError::InvalidName(_))
    ));
}

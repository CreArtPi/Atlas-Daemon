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
            cancelled: false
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
            cancelled: false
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

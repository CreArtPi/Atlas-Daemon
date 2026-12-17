//! 开发辅助：把 WAT 文本编译为 WASM 二进制（例如重新生成示例插件 `plugin.wasm`）。
//!
//! 用法：
//! ```text
//! cargo run -p atlas-plugin --example wat2wasm -- examples/minimal-node/plugins/demo/plugin.wat examples/minimal-node/plugins/demo/plugin.wasm
//! ```

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(input), Some(output)) = (args.next(), args.next()) else {
        eprintln!(
            "usage: cargo run -p atlas-plugin --example wat2wasm -- <input.wat> <output.wasm>"
        );
        std::process::exit(2);
    };
    match wat::parse_file(&input) {
        Ok(bytes) => match std::fs::write(&output, &bytes) {
            Ok(()) => println!("wrote {output} ({} bytes)", bytes.len()),
            Err(error) => {
                eprintln!("write {output} failed: {error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            eprintln!("parse {input} failed: {error}");
            std::process::exit(1);
        }
    }
}

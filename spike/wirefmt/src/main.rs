//! CLI for the scratch wire-format diagnostic.
//!
//! `bench` regenerates the headless measurements and artifacts. `terminal`
//! must run inside the disposable Ghostty window launched by `live.sh`; it
//! sends the same payloads in-band and via `t=s` and records exact replies.

mod terminal;

fn main() {
    let command = std::env::args().nth(1).unwrap_or_else(|| "bench".to_string());
    let result = match command.as_str() {
        "bench" => wirefmt::run_bench().map(|report| {
            print!("{report}");
            eprintln!(
                "wirefmt: wrote {}",
                wirefmt::out_dir().join("metrics").display()
            );
        }),
        "terminal" => terminal::run(),
        other => Err(format!("unknown command {other:?}; use bench or terminal")),
    };
    if let Err(err) = result {
        eprintln!("wirefmt: {err}");
        std::process::exit(1);
    }
}

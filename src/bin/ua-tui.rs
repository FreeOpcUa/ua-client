use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use clap::Parser;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use ua_client::engine::Engine;
use ua_client::logger;
use ua_client::tui;
use ua_client::tui::args::TuiArgs;

fn main() -> ExitCode {
    let args = TuiArgs::parse();

    let (log_tx, log_rx) = mpsc::unbounded_channel();
    logger::init_tracing(log_tx);

    let rt = match Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ua-tui: failed to build tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (engine, update_rx) = Engine::new(rt, log_rx);
    let panic_message = capture_panic_message();
    let outcome = catch_unwind(AssertUnwindSafe(|| tui::run(engine, update_rx, args)));
    match outcome {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(e)) => {
            eprintln!("ua-tui: {e}");
            ExitCode::FAILURE
        }
        Err(_) => {
            let msg = panic_message.lock().ok().and_then(|m| m.clone());
            eprintln!("ua-tui: {}", msg.unwrap_or_else(|| "panicked".to_string()));
            ExitCode::FAILURE
        }
    }
}

fn capture_panic_message() -> Arc<Mutex<Option<String>>> {
    let slot: Arc<Mutex<Option<String>>> = Arc::default();
    let sink = slot.clone();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut m) = sink.lock() {
            *m = Some(info.to_string());
        }
    }));
    slot
}

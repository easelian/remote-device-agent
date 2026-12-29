use rdh_agent::cli::{Action, parse};
use rdh_agent::error::Result;
use std::future::Future;

#[cfg(unix)]
async fn wait_for_shutdown() {
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}
#[cfg(not(unix))]
async fn wait_for_shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}

fn fail(error: impl std::fmt::Display) -> ! {
    eprintln!("Remote Device Hub: {error}");
    std::process::exit(1);
}
fn run_async(task: impl Future<Output = Result<()>>) {
    let workers = std::thread::available_parallelism().map_or(1, |count| count.get().min(4));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .unwrap_or_else(|error| fail(error));
    if let Err(error) = runtime.block_on(task) {
        fail(error);
    }
}
fn main() {
    if let Some(result) = rdh_agent::browser::run_internal_supervisor() {
        if let Err(error) = result {
            fail(error);
        }
        return;
    }
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match parse(&args) {
        Ok(Action::Help) => print!("{}", rdh_agent::cli::help()),
        Ok(Action::Version) => println!("{}", env!("CARGO_PKG_VERSION")),
        Ok(action @ (Action::Launch | Action::Trace(_) | Action::WorkDir(_))) => {
            run_async(async move {
                if let Action::WorkDir(directory) = &action {
                    rdh_agent::binding::select_work_dir(std::path::Path::new(directory))?;
                }
                let (stop, shutdown) = tokio::sync::watch::channel(false);
                let signal = tokio::spawn(async move {
                    wait_for_shutdown().await;
                    let _ = stop.send(true);
                });
                let result = match action {
                    Action::Trace(path) => {
                        rdh_agent::online_update::launch_with_trace(
                            shutdown,
                            Some(std::path::Path::new(&path)),
                        )
                        .await
                    }
                    _ => rdh_agent::online_update::launch(shutdown).await,
                };
                signal.abort();
                result
            })
        }
        Ok(Action::Mcp(command)) => run_async(rdh_agent::cli::run_mcp(command)),
        Ok(Action::Unbind) => run_async(rdh_agent::binding::unbind()),
        Ok(Action::Update) => run_async(rdh_agent::binding::update()),
        Ok(Action::Doctor) => {
            if let Err(error) = rdh_agent::installation::diagnose() {
                fail(error);
            }
        }
        Err(error) => fail(error),
    }
}

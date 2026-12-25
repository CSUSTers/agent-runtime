#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    use agent_runtime::fetch_cli::{FetchCli, FetchExit, HELP, run_fetch, run_proxy};
    use std::io::Write as _;

    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "proxy") {
        match run_proxy(args.collect()).await {
            Ok(code) => std::process::exit(code),
            Err(error) => fail("fetch proxy", &error),
        }
    }
    if std::env::args_os().any(|arg| arg == "--help" || arg == "-h") {
        // Unlike print!, this does not panic if nobody reads it.
        let _ = std::io::stdout().write_all(HELP.as_bytes());
        return;
    }

    let cli = match FetchCli::parse(std::env::args()) {
        Ok(cli) => cli,
        Err(error) => fail("fetch", &error),
    };
    match run_fetch(
        cli,
        tokio::io::stdin(),
        tokio::io::stdout(),
        tokio::io::stderr(),
    )
    .await
    {
        Ok(()) => std::process::exit(FetchExit::Success as i32),
        Err(error) if error.is_broken_pipe() => {
            std::process::exit(FetchExit::Success as i32);
        }
        Err(error) => fail("fetch", &error),
    }
}

#[cfg(target_os = "linux")]
fn fail(program: &str, error: &agent_runtime::fetch_cli::FetchError) -> ! {
    use std::io::Write as _;

    // Unlike eprintln!, this does not panic if nobody reads the message any more.
    let _ = writeln!(std::io::stderr(), "{program}: {error}");
    std::process::exit(error.exit_code() as i32);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("fetch: Linux Unix-domain descriptor passing is unavailable on this platform");
    std::process::exit(agent_runtime::fetch_cli::FetchExit::Unavailable as i32);
}

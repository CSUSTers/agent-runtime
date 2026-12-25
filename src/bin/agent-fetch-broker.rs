#[cfg(target_os = "linux")]
fn main() {
    if handle_arguments() {
        return;
    }
    // The allocator gives buffers of this size and larger ones back to the system as soon as they
    // are free. The size is the default, but it grows by itself unless it is set, and then the
    // broker needs more memory for decompressing than docs/deployment.md says.
    // SAFETY: there are no other threads yet.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
    run();
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn run() {
    use agent_runtime::{
        config::Environment,
        fetch_broker::{BrokerConfig, FetchBroker, log_line, log_panics},
    };

    let environment = Environment::default();
    let config = match BrokerConfig::from_env(|name| environment.get(name)) {
        Ok(config) => config,
        Err(error) => {
            log_line(error);
            std::process::exit(69);
        }
    };
    let unused = environment.unused();
    if !unused.is_empty() {
        log_line(format_args!(
            "warning: environment variables have no effect: {}",
            unused.join(", ")
        ));
    }
    if config.deny_cidrs.is_empty() {
        log_line(
            "warning: AGENT_FETCH_DENY_CIDRS is empty, commands can reach the public addresses of this deployment. Private and special addresses are always denied.",
        );
    }
    log_panics();
    let broker = match FetchBroker::from_config(config).await {
        Ok(broker) => broker,
        Err(error) => {
            log_line(error);
            std::process::exit(69);
        }
    };
    if let Err(error) = broker.serve().await {
        log_line(error);
        std::process::exit(69);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    if handle_arguments() {
        return;
    }
    eprintln!("fetch broker production execution requires Linux");
    std::process::exit(69);
}

fn handle_arguments() -> bool {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments.is_empty() {
        return false;
    }
    if arguments.len() == 1 && matches!(arguments[0].as_str(), "--help" | "-h") {
        println!(
            "Usage: agent-fetch-broker\n\nConfiguration is read from AGENT_FETCH_* environment variables."
        );
        return true;
    }
    eprintln!("agent-fetch-broker: unexpected command-line arguments");
    std::process::exit(64);
}

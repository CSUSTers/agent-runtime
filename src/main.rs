#[cfg(target_os = "linux")]
mod server;

fn main() -> anyhow::Result<()> {
    match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => run(),
        [command] if command == "healthcheck" => {
            let addr = agent_runtime::config::listen_addr(|name| std::env::var(name).ok())?;
            Ok(agent_runtime::healthcheck::check(addr)?)
        }
        _ => anyhow::bail!("usage: agent-runtime [healthcheck]"),
    }
}

#[cfg(target_os = "linux")]
use server::run;

#[cfg(not(target_os = "linux"))]
fn run() -> anyhow::Result<()> {
    anyhow::bail!("agent runtime production execution requires Linux")
}

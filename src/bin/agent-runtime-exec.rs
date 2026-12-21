#[cfg(target_os = "linux")]
fn main() {
    use agent_runtime::exec::{EXEC_CONFIG_FD, EXEC_CONFIG_FLAG};

    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(fd), None) if flag == EXEC_CONFIG_FLAG && fd == "3" => {
            let _ = agent_runtime::exec::exec_from_config_fd(EXEC_CONFIG_FD);
        }
        (Some(flag), Some(dir), None) if flag == "--probe-sandbox" && !dir.is_empty() => {
            let result = agent_runtime::sandbox::namespace::probe_namespace_in_helper(dir.as_ref());
            if serde_json::to_writer(std::io::stdout().lock(), &result).is_ok() {
                return;
            }
        }
        _ => {}
    }
    std::process::exit(78);
}

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("agent runtime production execution requires Linux")
}

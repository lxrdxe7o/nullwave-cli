use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;

use nullwave::cli::{Cli, run_cli};
use nullwave::config::{AppPaths, Config};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let paths = match AppPaths::resolve(cli.config.as_deref()) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("failed to resolve application paths: {err}");
            return ExitCode::from(1);
        }
    };
    let cfg = match Config::load(&paths.config_file) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("failed to load config: {err}");
            return ExitCode::from(1);
        }
    };

    match cli.command {
        Some(cmd) => ExitCode::from(run_cli(cmd, &cfg, &paths, cli.ws)),
        None => run_tui_entry(cfg, paths, &cli),
    }
}

fn run_tui_entry(cfg: Config, paths: AppPaths, cli: &Cli) -> ExitCode {
    let ws_override = match resolve_ws_override(cli.ws, Config::effective_ws_override()) {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    match nullwave::tui::run_tui(cfg, paths, cli.view, ws_override, cli.strip) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("nullwave error: {err}");
            ExitCode::from(1)
        }
    }
}

fn resolve_ws_override(
    cli_ws: Option<SocketAddr>,
    env_ws: Option<String>,
) -> Result<Option<SocketAddr>, String> {
    if let Some(addr) = cli_ws {
        return Ok(Some(addr));
    }
    let Some(raw) = env_ws else {
        return Ok(None);
    };
    raw.parse::<SocketAddr>()
        .map(Some)
        .map_err(|err| format!("invalid NULLWAVE_WS address '{raw}': {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_ws_override_prefers_cli_and_parses_env() {
        let cli_addr: SocketAddr = "127.0.0.1:4242".parse().unwrap();
        assert_eq!(
            resolve_ws_override(Some(cli_addr), Some("not-an-addr".into())),
            Ok(Some(cli_addr))
        );
        assert_eq!(
            resolve_ws_override(None, Some("127.0.0.1:9001".into())),
            Ok(Some("127.0.0.1:9001".parse().unwrap()))
        );
        assert_eq!(resolve_ws_override(None, None), Ok(None));
        assert!(resolve_ws_override(None, Some("bad-endpoint".into())).is_err());
    }
}

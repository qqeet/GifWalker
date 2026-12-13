#![cfg_attr(windows, windows_subsystem = "windows")]

use std::env;
use std::path::PathBuf;
use std::process;

use gifwalker::app::{exit_instance, run, run_preview};
use gifwalker::runner::{run_live, run_probe, LiveMode};
use gifwalker::selftest::run_self_test;

#[derive(Debug, PartialEq)]
enum CliCommand {
    Run(bool),
    Exit,
    SelfTest(Option<PathBuf>),
    Preview(Option<PathBuf>),
    Probe(PathBuf, PathBuf, bool),
    Live(PathBuf, PathBuf, f64, LiveMode),
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = dispatch(&args);
    process::exit(code);
}

fn parse_args(args: &[String]) -> Result<CliCommand, i32> {
    if args.is_empty() {
        return Ok(CliCommand::Run(false));
    }

    match args[0].as_str() {
        "--settings" => {
            if args.len() != 1 {
                return Err(1);
            }
            Ok(CliCommand::Run(true))
        }
        "--exit" => {
            if args.len() != 1 {
                return Err(1);
            }
            Ok(CliCommand::Exit)
        }
        "--self-test" => {
            if args.len() > 2 {
                return Err(1);
            }
            Ok(CliCommand::SelfTest(args.get(1).map(PathBuf::from)))
        }
        "--preview" => {
            if args.len() > 2 {
                return Err(1);
            }
            Ok(CliCommand::Preview(args.get(1).map(PathBuf::from)))
        }
        "--probe" => {
            if args.len() != 3 && !(args.len() == 4 && args[3] == "--no-hash") {
                return Err(1);
            }
            Ok(CliCommand::Probe(
                PathBuf::from(&args[1]),
                PathBuf::from(&args[2]),
                args.len() == 4,
            ))
        }
        "--live" => {
            if args.len() != 5 {
                return Err(1);
            }
            let seconds: f64 = match args[3].parse::<f64>() {
                Ok(v) if v.is_finite() && v > 0.0 => v,
                _ => return Err(1),
            };
            let mode = match args[4].as_str() {
                "moving" => LiveMode::Moving,
                "idle" => LiveMode::Idle,
                _ => return Err(1),
            };
            Ok(CliCommand::Live(
                PathBuf::from(&args[1]),
                PathBuf::from(&args[2]),
                seconds,
                mode,
            ))
        }
        _ => Err(1),
    }
}

fn dispatch(args: &[String]) -> i32 {
    match parse_args(args) {
        Ok(CliCommand::Run(open_settings)) => run(open_settings),
        Ok(CliCommand::Exit) => exit_instance(),
        Ok(CliCommand::SelfTest(out)) => run_self_test(out.as_deref()),
        Ok(CliCommand::Preview(out)) => run_preview(out.as_deref()),
        Ok(CliCommand::Probe(input, output, no_hash)) => run_probe(&input, &output, no_hash),
        Ok(CliCommand::Live(input, output, seconds, mode)) => {
            run_live(&input, &output, seconds, mode)
        }
        Err(code) => code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn cli_flags_parse_expected_commands() {
        assert_eq!(parse_args(&[]), Ok(CliCommand::Run(false)));
        assert_eq!(parse_args(&s(&["--settings"])), Ok(CliCommand::Run(true)));
        assert_eq!(parse_args(&s(&["--settings", "extra"])), Err(1));
        assert_eq!(parse_args(&s(&["--exit"])), Ok(CliCommand::Exit));
        assert_eq!(parse_args(&s(&["--exit", "extra"])), Err(1));
        assert_eq!(
            parse_args(&s(&["--self-test"])),
            Ok(CliCommand::SelfTest(None))
        );
        assert_eq!(
            parse_args(&s(&["--preview"])),
            Ok(CliCommand::Preview(None))
        );
        assert_eq!(parse_args(&s(&["--unknown"])), Err(1));
    }
}

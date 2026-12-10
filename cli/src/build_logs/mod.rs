//! `sylphx build logs` and build/attempt streaming for `sylphx logs`.

use std::io::Write;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use sylphx::build::{self as bld, ReadBuildLogsRequest};
use sylphx::{Client, Error};

use crate::{Defaults, Failure};

mod native_logs;

const EXIT_PLATFORM: u8 = 125;
pub(super) const EXIT_INTERRUPTED: u8 = 130;
const FOLLOW_WAIT: &str = "20s";
const RETRY: Duration = Duration::from_secs(2);
const MAX_FAILED_READS: u32 = 5;

pub(super) struct Out {
    pub json: bool,
    pub quiet: bool,
}

impl Out {
    pub(super) fn progress(&self, text: &str) {
        if !self.json && !self.quiet {
            eprintln!("sylphx: {text}");
        }
    }

    pub(super) fn stdout(&self, bytes: &[u8]) {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(bytes);
        let _ = o.flush();
    }

    pub(super) fn stderr(&self, bytes: &[u8]) {
        let mut e = std::io::stderr().lock();
        let _ = e.write_all(bytes);
        let _ = e.flush();
    }
}

pub(super) async fn interrupted() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// `sylphx build logs <build> [--follow]`: the log of a Build on the service.
pub fn command() -> Command {
    Command::new("logs")
        .about("Print a build's log; with --follow, keep printing until the build ends")
        .long_about("Prints the log of a Build created by `sylphx build run`, oldest line first: the command's stdout to stdout, its stderr and the platform's `sylphx:` lines to stderr. <BUILD> is a build name (orgs/{org}/projects/{project}/builds/{build}) or the id of a build in the linked project. With --follow the command waits for new lines and returns when the build has ended; without it, it prints what is written now.\n\nExample: sylphx build logs b01j8x --follow")
        .after_long_help("For Hosting, pass the build attempt name from release build-attempts list, or its bda_ ID in the linked environment. Hosting output combines the build container streams. The latest --show-cursor value on stderr can be passed to --cursor to resume.")
        .arg(
            Arg::new("cursor")
                .long("cursor")
                .value_name("TOKEN")
                .help("Resume a Hosting build attempt after this cursor"),
        )
        .arg(
            Arg::new("show-cursor")
                .long("show-cursor")
                .action(ArgAction::SetTrue)
                .help("Print the Hosting log cursor to stderr after each page"),
        )
        .arg(
            Arg::new("build")
                .value_name("BUILD")
                .required(true)
                .index(1)
                .help("The build name or id"),
        )
        .arg(
            Arg::new("follow")
                .long("follow")
                .short('f')
                .action(ArgAction::SetTrue)
                .help("Wait for new lines until the build ends"),
        )
}

/// `sylphx build logs`.
pub async fn logs(client: Result<Client, Failure>, m: &ArgMatches) -> Result<(), Failure> {
    let client = client?;
    let arg = m.get_one::<String>("build").cloned().unwrap_or_default();
    logs_for_target(&client, &arg, m).await
}

/// Shared build / build-attempt log streamer for `sylphx build logs` and `sylphx logs <id>`.
pub async fn logs_for_target(client: &Client, arg: &str, m: &ArgMatches) -> Result<(), Failure> {
    if native_logs::is_attempt(arg) {
        return native_logs::run(client, arg, m).await;
    }
    if m.get_one::<String>("cursor").is_some() || m.get_flag("show-cursor") {
        return Err(Failure::Usage(
            "--cursor and --show-cursor require a Hosting build attempt".into(),
        ));
    }
    let name = if arg.starts_with("orgs/") {
        arg.to_string()
    } else {
        let mut defaults = Defaults {
            client,
            link: None,
            org: m.try_get_one::<String>("org").ok().flatten().cloned(),
        };
        let project = defaults.at("orgs/{org}/projects/{project}").await?;
        format!("{project}/builds/{arg}")
    };
    let out = Out {
        json: false,
        quiet: false,
    };
    tokio::select! {
        r = follow_build(client, &name, &out, m.get_flag("follow")) => r,
        _ = interrupted() => Err(Failure::Exit(EXIT_INTERRUPTED)),
    }
}

async fn follow_build(client: &Client, name: &str, out: &Out, wait: bool) -> Result<(), Failure> {
    let mut token = String::new();
    let mut failed = 0u32;
    loop {
        let mut req = ReadBuildLogsRequest::default();
        req.name = name.to_owned();
        req.page_token = token.clone();
        if wait {
            req.wait = FOLLOW_WAIT.into();
        }
        let page = match client.build().logs().read(req).await {
            Ok(p) => {
                failed = 0;
                p
            }
            Err(e) => {
                failed += 1;
                if failed >= MAX_FAILED_READS {
                    return Err(read_log_failure(&e));
                }
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        let empty = page.lines.is_empty();
        for l in &page.lines {
            emit_line(out, &l.stream, &l.text);
        }
        if page.next_page_token.is_empty() {
            return Ok(());
        }
        token = page.next_page_token;
        if !wait && empty {
            return Ok(());
        }
    }
}

fn emit_line(out: &Out, stream: &str, text: &str) {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(b'\n');
    match stream {
        "stdout" => out.stdout(&bytes),
        "system" => out.progress(text.strip_prefix("sylphx: ").unwrap_or(text)),
        _ => out.stderr(&bytes),
    }
}

fn read_log_failure(e: &Error) -> Failure {
    match e {
        Error::Api {
            retryable, status, ..
        } if *retryable || *status == 501 || *status == 503 => Failure::Exit(EXIT_PLATFORM),
        Error::Transport(_) => Failure::Exit(EXIT_PLATFORM),
        Error::Api {
            code,
            status,
            detail,
            request_id,
            ..
        } => {
            let suffix = request_id
                .as_deref()
                .map(|id| format!(" ({id})"))
                .unwrap_or_default();
            let msg = if detail.is_empty() {
                format!("HTTP {status} {}{suffix}", code.as_str())
            } else {
                format!("HTTP {status} {}: {detail}{suffix}", code.as_str())
            };
            Failure::Refused(format!("reading the build log: {msg}"))
        }
        other => Failure::Refused(format!("reading the build log: {other}")),
    }
}

#[allow(dead_code)]
fn _use_bld(_: bld::Build) {}

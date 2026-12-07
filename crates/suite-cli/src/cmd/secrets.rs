//! `asuite secrets`: run-time credentials. Values reach only the standard
//! output of `get` and the environment of the command `exec` becomes.

use super::{print_report, report, write_json};
use clap::Subcommand;
use staix_cli_output::Role;
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process,
};
use suite_catalog::Result;
use suite_secrets::{
    Change, Credit, Id, Kind, Provider, Secrets, SetMetadata, bundle, dotenv, import, trim_value,
};

#[derive(Subcommand)]
pub(super) enum Command {
    /// List ids, kinds, sizes, dates and expiry, never values.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Print the absolute file path of a secret.
    Path { id: String },
    /// Exit non-zero unless every named secret is present and readable.
    Check {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },
    /// Print a secret's value on standard output.
    Get {
        id: String,
        /// Print one variable of an env secret.
        #[arg(long, value_name = "NAME")]
        key: Option<String>,
    },
    /// Replace this process with a command that sees the named secrets.
    Exec {
        /// Use a registered API credit only if the governor admits a paid launch.
        #[arg(long, value_name = "ID")]
        overflow_credit: Option<String>,
        /// Set VAR to a value secret, or to KEY of an env secret.
        #[arg(long = "env", value_name = "VAR=ID[#KEY]")]
        env: Vec<String>,
        /// Set every variable of an env secret.
        #[arg(long = "env-file", value_name = "ID")]
        env_file: Vec<String>,
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<OsString>,
    },
    /// Report modes, symlinks, index drift, expiry and unclassifiable files.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Store the value read from standard input.
    Set {
        id: String,
        /// env, value or file. Parsed here, not by clap, which would echo it.
        #[arg(long)]
        kind: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, value_name = "YYYY-MM-DD")]
        expires: Option<String>,
        /// API credit provider (anthropic or openai).
        #[arg(long)]
        provider: Option<String>,
        /// Dedicated account label used by the credit and spend sources.
        #[arg(long)]
        credit_account: Option<String>,
        /// Monthly admission cap in USD. Defaults to zero for a credit.
        #[arg(long)]
        monthly_cap_usd: Option<String>,
        /// Write the change; without it, only preview.
        #[arg(long)]
        apply: bool,
        /// Catches a value given as an argument, so the refusal can omit it.
        #[arg(hide = true, num_args = 0.., allow_hyphen_values = true)]
        stray: Vec<OsString>,
    },
    /// Move a secret to its previous generation and drop its index entry.
    Rm {
        id: String,
        #[arg(long)]
        apply: bool,
    },
    /// Swap a secret with its previous generation.
    Undo {
        id: String,
        #[arg(long)]
        apply: bool,
    },
    /// Propose an id and kind for each file of a directory; copy taken files with --apply.
    Import {
        dir: PathBuf,
        /// Take files matching GLOB even when their names look like no credential.
        #[arg(long, value_name = "GLOB")]
        take: Vec<String>,
        /// Skip files matching GLOB.
        #[arg(long, value_name = "GLOB")]
        skip: Vec<String>,
        #[arg(long)]
        apply: bool,
    },
    /// Write an age-encrypted bundle of the store.
    Export {
        #[arg(long, value_name = "FILE")]
        to: PathBuf,
        /// An age1 X25519 recipient.
        #[arg(long = "recipient", required = true, value_name = "R")]
        recipients: Vec<String>,
        /// Decrypt the bundle again and compare it before writing.
        #[arg(long, value_name = "PATH")]
        identity: Option<PathBuf>,
        /// Write the bundle; without it, only preview.
        #[arg(long)]
        apply: bool,
    },
    /// Restore secrets from a bundle.
    Restore {
        file: PathBuf,
        #[arg(long, value_name = "PATH")]
        identity: PathBuf,
        #[arg(long)]
        apply: bool,
    },
}

pub(super) fn run(suite_home: &Path, command: Command) -> Result<()> {
    let secrets = Secrets::new(suite_home)?;
    match command {
        Command::List { json } => list(&secrets, json),
        Command::Path { id } => {
            println!("{}", secrets.path(&Id::parse(&id)?)?.display());
            Ok(())
        }
        Command::Check { ids } => {
            // The answer is the exit status alone.
            let present = ids
                .iter()
                .all(|id| Id::parse(id).is_ok_and(|id| secrets.get(&id).is_ok()));
            if !present {
                process::exit(1);
            }
            Ok(())
        }
        Command::Get { id, key } => get(&secrets, &id, key.as_deref()),
        Command::Exec {
            env,
            env_file,
            command,
            overflow_credit,
        } => {
            let overflow = overflow_credit
                .map(|id| -> Result<_> {
                    secrets.overflow_value(&Id::parse(&id)?, |credit| {
                        let tool = match credit.provider {
                            Provider::Anthropic => suite_govern::ToolKind::Claude,
                            Provider::Openai => suite_govern::ToolKind::Codex,
                        };
                        Ok(suite_govern::allows_overflow(
                            suite_home,
                            tool,
                            &std::env::current_dir()?,
                            &credit.account,
                            credit.monthly_cap_usd,
                        )?)
                    })
                })
                .transpose()?;
            exec(&secrets, &env, &env_file, &command, overflow)
        }
        Command::Doctor { json } => doctor(&secrets, json),
        Command::Set {
            id,
            kind,
            description,
            expires,
            apply,
            stray,
            provider,
            credit_account,
            monthly_cap_usd,
        } => {
            if !stray.is_empty() {
                return Err(
                    "set reads the value from standard input, never from an argument; \
                     remove the argument (and the value from your shell history)"
                        .into(),
                );
            }
            let kind = kind.parse::<Kind>()?;
            let mut value = Vec::new();
            io::stdin()
                .lock()
                .take(suite_secrets::MAX_VALUE_BYTES + 1)
                .read_to_end(&mut value)?;
            let credit = match (provider.as_deref(), credit_account, monthly_cap_usd) {
                (None, None, None) => None,
                (Some(provider), Some(account), cap) => {
                    let provider = match provider {
                        "anthropic" => Provider::Anthropic,
                        "openai" => Provider::Openai,
                        _ => return Err("unknown credit provider: use anthropic or openai".into()),
                    };
                    let monthly_cap_usd = cap.as_deref().unwrap_or("0").parse().map_err(
                        |_| "invalid monthly cap: supply a finite non-negative number of USD",
                    )?;
                    Some(Credit {
                        provider,
                        account,
                        monthly_cap_usd,
                    })
                }
                _ => {
                    return Err("credit metadata needs both --provider and --credit-account".into());
                }
            };
            let change = secrets.set_with_metadata(
                &Id::parse(&id)?,
                kind,
                value,
                SetMetadata {
                    description,
                    expires,
                    credit,
                },
                apply,
            )?;
            show_change(&change, Some(kind));
            Ok(())
        }
        Command::Rm { id, apply } => {
            show_change(&secrets.remove(&Id::parse(&id)?, apply)?, None);
            Ok(())
        }
        Command::Undo { id, apply } => {
            show_change(&secrets.undo(&Id::parse(&id)?, apply)?, None);
            Ok(())
        }
        Command::Import {
            dir,
            take,
            skip,
            apply,
        } => {
            import::check_source(&secrets, &dir)?;
            let mut rows = import::plan(&dir, &take, &skip)?;
            import::mark_destination_conflicts(&secrets, &mut rows)?;
            for row in &rows {
                match (&row.id, row.kind, &row.skipped) {
                    (Some(id), Some(kind), _) => {
                        println!("take  {}  ->  {id} ({kind})", row.source)
                    }
                    (_, _, Some(reason)) => println!("skip  {}  {reason}", row.source),
                    _ => {}
                }
            }
            if apply {
                let count = import::apply(&secrets, &dir, &rows)?;
                println!("imported {count} secrets; the source is unchanged");
            } else {
                println!("preview only; rerun with --apply to copy the taken files");
            }
            Ok(())
        }
        Command::Export {
            to,
            recipients,
            identity,
            apply,
        } => {
            let exported = bundle::export(&secrets, &to, &recipients, identity.as_deref(), apply)?;
            println!(
                "{} {} secrets to {} ({} bytes{})",
                if exported.applied {
                    "exported"
                } else {
                    "would export"
                },
                exported.ids,
                to.display(),
                exported.bytes,
                if exported.verified { ", verified" } else { "" }
            );
            if !exported.applied {
                println!("preview only; rerun with --apply to write");
            }
            Ok(())
        }
        Command::Restore {
            file,
            identity,
            apply,
        } => {
            let rows = bundle::restore(&secrets, &file, &identity, apply)?;
            for row in &rows {
                println!("{}  {}  ({} bytes)", row.state, row.id, row.size);
            }
            if !apply {
                println!("preview only; rerun with --apply to write");
            }
            Ok(())
        }
    }
}

fn list(secrets: &Secrets, json: bool) -> Result<()> {
    let listing = secrets.list()?;
    if json {
        return write_json(&listing);
    }
    let (mut human, color) = report();
    human.section("Secrets", None);
    for row in &listing {
        let size = row
            .size
            .map_or_else(|| "missing".to_owned(), |size| format!("{size} bytes"));
        let expires = row.expires.as_deref().map_or_else(String::new, |date| {
            format!("  expires {date} ({})", row.expiry)
        });
        human.note(
            &format!(
                "{}  {}  {size}  updated {}{expires}",
                row.id, row.kind, row.updated
            ),
            Some(Role::Value),
        );
    }
    if listing.is_empty() {
        human.note("no secrets", Some(Role::Hint));
    }
    print_report(&human, color)
}

fn get(secrets: &Secrets, id: &str, key: Option<&str>) -> Result<()> {
    let id = Id::parse(id)?;
    let (kind, value) = secrets.get(&id)?;
    let value = match (kind, key) {
        (Kind::Env, Some(key)) => {
            dotenv::get(&value, key).map_err(|error| format!("secret {id}: {error}"))?
        }
        (_, Some(_)) => return Err(format!("--key needs an env secret; {id} is {kind}").into()),
        (Kind::Value, None) => trim_value(&value).to_vec(),
        (Kind::Env | Kind::File, None) => value,
    };
    let mut output = io::stdout().lock();
    output.write_all(&value)?;
    output.flush()?;
    Ok(())
}

/// Resolve every reference, then replace this process with `command`.
fn exec(
    secrets: &Secrets,
    env: &[String],
    env_file: &[String],
    command: &[OsString],
    overflow: Option<(&'static str, Vec<u8>)>,
) -> Result<()> {
    let mut variables: Vec<(String, Vec<u8>)> = Vec::new();
    for id in env_file {
        let id = Id::parse(id)?;
        let (kind, value) = secrets.get(&id)?;
        if kind != Kind::Env {
            return Err(format!("--env-file needs an env secret; {id} is {kind}").into());
        }
        variables.extend(dotenv::parse(&value).map_err(|error| format!("secret {id}: {error}"))?);
    }
    for binding in env {
        let (name, reference) = binding
            .split_once('=')
            .ok_or("--env expects VAR=ID[#KEY]")?;
        if !dotenv::valid_key(name) {
            return Err("--env has an invalid variable name".into());
        }
        let (id, key) = match reference.split_once('#') {
            Some((id, key)) => (id, Some(key)),
            None => (reference, None),
        };
        let id = Id::parse(id)?;
        let (kind, value) = secrets.get(&id)?;
        let value = match (kind, key) {
            (Kind::Env, Some(key)) => {
                dotenv::get(&value, key).map_err(|error| format!("secret {id}: {error}"))?
            }
            (Kind::Value, None) => trim_value(&value).to_vec(),
            (Kind::Env, None) => {
                return Err(format!(
                    "{id} is an env secret; name a variable with {id}#KEY or use --env-file"
                )
                .into());
            }
            (Kind::Value, Some(_)) => {
                return Err(format!("{id} is a value secret; drop #KEY").into());
            }
            (Kind::File, _) => {
                return Err(format!(
                    "{id} is a file secret; pass its path from `asuite secrets path {id}` instead"
                )
                .into());
            }
        };
        variables.retain(|(known, _)| known != name);
        variables.push((name.to_owned(), value));
    }
    if let Some((name, value)) = overflow {
        if variables.iter().any(|(explicit, _)| explicit == name)
            || std::env::var_os(name).is_some()
        {
            return Err(format!(
                "overflow conflicts with {name}: unset it or remove its --env or --env-file binding"
            )
            .into());
        }
        variables.push((name.to_owned(), value));
    }
    let program = &command[0];
    let error = process::Command::new(program)
        .args(&command[1..])
        .envs(
            variables
                .into_iter()
                .map(|(name, value)| (name, OsString::from_vec(value))),
        )
        .exec();
    Err(format!("cannot run {}: {error}", program.to_string_lossy()).into())
}

fn doctor(secrets: &Secrets, json: bool) -> Result<()> {
    let health = secrets.doctor()?;
    if json {
        return write_json(&health);
    }
    let (mut human, color) = report();
    human.section("Secrets doctor", None);
    show_health(&mut human, &health);
    print_report(&human, color)
}

/// The summary line `status` and `doctor` print, then each finding and its repair.
pub(super) fn show_health(report: &mut staix_cli_output::Report, health: &suite_secrets::Health) {
    report.note(
        &format!(
            "Secrets  {} entries  {} findings",
            health.entries,
            health.findings.len()
        ),
        Some(Role::Value),
    );
    if health.recovered {
        report.note("Completed a pending secrets write.", Some(Role::Value));
    }
    for finding in &health.findings {
        report.note(
            &format!("{}  {}", finding.code, finding.detail),
            Some(Role::Value),
        );
        report.note(&finding.repair, Some(Role::Hint));
    }
}

fn show_change(change: &Change, kind: Option<Kind>) {
    let kind = kind.map_or_else(String::new, |kind| format!("{kind}, "));
    if change.applied {
        println!(
            "{} {} ({kind}{} bytes)",
            past(change.action),
            change.id,
            change.size
        );
    } else {
        println!(
            "would {} {} ({kind}{} bytes); rerun with --apply to write",
            change.action, change.id, change.size
        );
    }
}

fn past(action: &str) -> &str {
    match action {
        "add" => "added",
        "replace" => "replaced",
        "remove" => "removed",
        "undo" => "restored the previous generation of",
        other => other,
    }
}

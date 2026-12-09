#[path = "launch_command.rs"]
mod launch_command;

use crate::{GovernError, LaunchPlan, Mode, Policy, ToolKind};
use serde::Serialize;
use std::{collections::BTreeMap, ffi::OsString, path::Path};

#[derive(Default, Serialize)]
pub struct LaunchOverrides {
    env: BTreeMap<&'static str, String>,
    args: Vec<String>,
    #[serde(skip)]
    account: Option<String>,
}

impl LaunchPlan {
    pub fn existing_session(&self, args: &[OsString]) -> bool {
        self.skip_reason(args) == Some(launch_command::EXISTING_SESSION)
    }

    fn session_option(&self, args: &[OsString]) -> bool {
        match self.tool {
            ToolKind::Claude => has_option(
                args,
                &[
                    "--resume",
                    "-r",
                    "--continue",
                    "-c",
                    "--cloud",
                    "--teleport",
                    "--from-pr",
                ],
            ),
            ToolKind::Codex => false,
            ToolKind::Kimi => has_option(
                args,
                &["--session", "-S", "--continue", "-c", "--resume", "-r"],
            ),
            ToolKind::Qwen => {
                has_option(args, &["--resume", "-r", "--continue", "-c", "--session"])
            }
            // Pi can open an existing session with --session-id.
            ToolKind::Pi => has_option(
                args,
                &[
                    "--resume",
                    "-r",
                    "--continue",
                    "-c",
                    "--session",
                    "--session-id",
                    "--fork",
                ],
            ),
        }
    }

    fn skip_reason(&self, args: &[OsString]) -> Option<&'static str> {
        if self.session_option(args) {
            Some(launch_command::EXISTING_SESSION)
        } else {
            launch_command::skip_reason(self.tool, args)
        }
    }

    pub fn mcp_config<'a>(&self, policy: &'a Policy, args: &[OsString]) -> Option<&'a toml::Table> {
        if self.skip_reason(args).is_some()
            || self.tool != ToolKind::Claude
            || policy.profile_mode != Mode::Enforce
            || has_option(args, &["--mcp-config", "--strict-mcp-config", "--settings"])
        {
            return None;
        }
        policy.mcp.get(self.mcp_profile.as_ref()?)
    }

    pub fn overrides(
        &mut self,
        policy: &Policy,
        args: &[OsString],
        preset: impl Fn(&str) -> bool,
    ) -> Result<LaunchOverrides, GovernError> {
        let mut launch = LaunchOverrides::default();
        if let Some(reason) = self.skip_reason(args) {
            self.reason = format!("{reason}; {}", self.reason);
            return Ok(launch);
        }
        let options = args.iter().take_while(|arg| *arg != "--");
        let has = |flags: &[&str]| has_option(args, flags);
        let home = match self.tool {
            ToolKind::Claude => "CLAUDE_CONFIG_DIR",
            ToolKind::Codex => "CODEX_HOME",
            ToolKind::Kimi => "KIMI_CODE_HOME",
            ToolKind::Qwen => "QWEN_HOME",
            ToolKind::Pi => "PI_CODING_AGENT_DIR",
        };
        let user_config = match self.tool {
            ToolKind::Claude => has(&["--settings"]),
            // Inline TOML overrides can set any key, including in an inline table.
            ToolKind::Codex => {
                has(&["--config", "--profile"])
                    || options.clone().any(|arg| {
                        let arg = arg.to_string_lossy();
                        arg.starts_with("-c") || arg.starts_with("-p")
                    })
            }
            ToolKind::Kimi => has(&["--config", "--config-file", "--agent", "--agent-file"]),
            ToolKind::Qwen => false,
            ToolKind::Pi => has(&["--agent-dir"]),
        };
        if preset(home) || (self.tool == ToolKind::Kimi && preset("KIMI_HOME")) || user_config {
            if policy.account_mode != Mode::Off {
                self.reason = format!("home preset; {}", self.reason);
            }
        } else if policy.account_mode == Mode::Enforce
            && let Some(account) = self.account(policy)
        {
            let value = account
                .home
                .to_str()
                .ok_or(GovernError("account home is not UTF-8"))?;
            launch.env.insert(home, value.to_owned());
            launch.account = Some(account.label.clone());
        }

        if policy.model_mode == Mode::Enforce && !user_config {
            match self.tool {
                ToolKind::Claude => {
                    launch.option("--model", self.model.as_ref(), has(&["--model"]));
                    launch.option("--effort", self.effort.as_ref(), has(&["--effort"]));
                }
                ToolKind::Codex => {
                    if let Some(model) = &self.model
                        && !has(&["--model", "-m"])
                        && !options
                            .clone()
                            .any(|arg| arg.to_string_lossy().starts_with("-m"))
                    {
                        launch.config("model", format!("{model:?}"));
                    }
                    if let Some(effort) = &self.effort
                        && !has(&["--effort"])
                    {
                        launch.config("model_reasoning_effort", format!("{effort:?}"));
                    }
                }
                _ => {}
            }
        }
        if policy.context_mode == Mode::Enforce
            && let Some(tokens) = self.compact_tokens
            && !user_config
        {
            match self.tool {
                ToolKind::Claude
                    if !preset("CLAUDE_CODE_AUTO_COMPACT_WINDOW") && !has(&["--autocompact"]) =>
                {
                    launch
                        .env
                        .insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW", tokens.to_string());
                }
                ToolKind::Codex => {
                    launch.config("model_auto_compact_token_limit", tokens.to_string())
                }
                _ => {}
            }
        }
        if self.tool == ToolKind::Claude
            && policy.subagent_mode == Mode::Enforce
            && !preset("CLAUDE_CODE_SUBAGENT_MODEL")
            && !user_config
            && let Some(model) = &self.subagent_model
        {
            launch
                .env
                .insert("CLAUDE_CODE_SUBAGENT_MODEL", model.clone());
        }
        Ok(launch)
    }
}

fn has_option(args: &[OsString], flags: &[&str]) -> bool {
    args.iter().take_while(|arg| *arg != "--").any(|arg| {
        let arg = arg.to_string_lossy();
        flags.iter().any(|flag| {
            arg == *flag
                || arg
                    .strip_prefix(flag)
                    .is_some_and(|tail| tail.starts_with('='))
        })
    })
}

impl LaunchOverrides {
    /// Label of the account whose home these overrides set.
    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    pub fn set_mcp_config(&mut self, path: &Path) -> Result<(), GovernError> {
        let path = path
            .to_str()
            .ok_or(GovernError("govern MCP file path is not UTF-8"))?;
        self.args.extend([
            "--strict-mcp-config".to_owned(),
            "--mcp-config".to_owned(),
            path.to_owned(),
        ]);
        Ok(())
    }

    fn option(&mut self, name: &str, value: Option<&String>, preset: bool) {
        if let Some(value) = value.filter(|_| !preset) {
            self.args.extend([name.to_owned(), value.clone()]);
        }
    }

    fn config(&mut self, key: &str, value: String) {
        self.args
            .extend(["-c".to_owned(), format!("{key}={value}")]);
    }
}

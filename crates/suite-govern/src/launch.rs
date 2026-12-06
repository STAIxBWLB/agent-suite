use crate::{GovernError, LaunchPlan, Mode, Policy, ToolKind};
use serde::Serialize;
use std::{collections::BTreeMap, ffi::OsString, path::Path};

#[derive(Default, Serialize)]
pub struct LaunchOverrides {
    env: BTreeMap<&'static str, String>,
    args: Vec<String>,
}

impl LaunchPlan {
    pub fn existing_session(&self, args: &[OsString]) -> bool {
        let resume_flag = has_option(
            args,
            &["--resume", "--continue", "--session", "--session-id", "-r"],
        );
        let continue_flag = self.tool == ToolKind::Claude && has_option(args, &["-c"]);
        let codex_command = self.tool == ToolKind::Codex
            && args
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "resume" || arg == "fork");
        resume_flag || continue_flag || codex_command
    }

    pub fn mcp_config<'a>(&self, policy: &'a Policy, args: &[OsString]) -> Option<&'a toml::Table> {
        if self.existing_session(args)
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
        if self.existing_session(args) {
            self.reason = format!("existing session; {}", self.reason);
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
        if preset(home)
            || (self.tool == ToolKind::Kimi && preset("KIMI_HOME"))
            || has(&[
                "--home",
                "--profile",
                "-p",
                "--settings",
                "--config",
                "--config-file",
            ])
        {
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
        }

        // A Codex override may use any TOML key, including a quoted key or
        // an inline table. Preserve the person's whole config in that case.
        let user_config = has(&["-c", "--config", "--profile", "-p", "--settings"])
            || options
                .clone()
                .any(|arg| self.tool == ToolKind::Codex && arg.to_string_lossy().starts_with("-c"));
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
                ToolKind::Claude if !preset("CLAUDE_CODE_AUTO_COMPACT_WINDOW") => {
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

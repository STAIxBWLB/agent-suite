use crate::ToolKind;
use std::ffi::OsString;

pub(super) const EXISTING_SESSION: &str = "existing session";

pub(super) fn skip_reason(tool: ToolKind, args: &[OsString]) -> Option<&'static str> {
    let (position, command) = command_position(args, value_options(tool))?;
    if tool == ToolKind::Codex && matches!(command, "exec" | "e") {
        return match command_position(&args[position + 1..], CODEX_VALUES)?.1 {
            "resume" => Some(EXISTING_SESSION),
            "review" | "help" => Some("non-launch command"),
            _ => None,
        };
    }
    match (tool, command) {
        (ToolKind::Claude, "attach" | "respawn")
        | (ToolKind::Codex, "resume" | "fork")
        | (ToolKind::Kimi, "fork")
        | (ToolKind::Qwen, "attach") => Some(EXISTING_SESSION),
        (
            ToolKind::Claude,
            "accept-program" | "agents" | "auth" | "auto-mode" | "doctor" | "gateway" | "import"
            | "install" | "logs" | "mcp" | "plugin" | "plugins" | "purge" | "rm" | "setup-token"
            | "stop" | "kill" | "ultrareview" | "update" | "upgrade",
        )
        | (
            ToolKind::Codex,
            "review" | "login" | "logout" | "mcp" | "plugin" | "mcp-server" | "app-server"
            | "remote-control" | "app" | "completion" | "update" | "doctor" | "sandbox" | "debug"
            | "apply" | "a" | "archive" | "delete" | "unarchive" | "cloud" | "exec-server"
            | "features" | "help",
        )
        | (
            ToolKind::Kimi,
            "export" | "provider" | "session" | "acp" | "web" | "rc" | "remote" | "login"
            | "doctor" | "vis" | "install-desktop" | "app" | "migrate" | "import-sessions"
            | "upgrade" | "update",
        )
        | (
            ToolKind::Qwen,
            "agents" | "autofix-pr" | "auth" | "batch" | "board" | "channel" | "extensions"
            | "hooks" | "mcp" | "memory" | "review" | "sandbox" | "serve" | "daemon" | "sessions"
            | "update",
        )
        | (
            ToolKind::Pi,
            "install" | "remove" | "uninstall" | "update" | "list" | "config" | "auth" | "mcp",
        ) => Some("non-launch command"),
        _ => None,
    }
}

const CODEX_VALUES: &str =
    "-c --config --enable --disable --remote --remote-auth-token-env -i --image -m --model
         --local-provider -p --profile -s --sandbox -C --cd --add-dir -a --ask-for-approval
         --output-schema --color -o --output-last-message";

fn value_options(tool: ToolKind) -> &'static str {
    match tool {
        ToolKind::Claude => {
            "--add-dir --agent --agents --allowedTools --allowed-tools --append-system-prompt
         --autocompact --betas --cloud -d --debug --debug-file --disallowedTools
         --disallowed-tools --effort --environment --fallback-model --file --input-format
         --json-schema --max-budget-usd --mcp-config --model -n --name --output-format
         --permission-mode --permission-prompts --plugin-dir --plugin-url -p --print --prompt-suggestions
         --remote-control --remote-control-session-name-prefix --session-id --setting-sources
         --settings --system-prompt --system-prompt-snapshot --tools -w --worktree"
        }
        ToolKind::Codex => CODEX_VALUES,
        ToolKind::Kimi => {
            "-m --model -p --prompt --output-format --skills-dir --agent --agent-file --add-dir
         --config --config-file"
        }
        ToolKind::Qwen => {
            "--telemetry-target --telemetry-otlp-endpoint --telemetry-otlp-protocol
         --telemetry-outfile --proxy -m --model --advisor --workflow-mode --fallback-model -p
         --prompt -i --prompt-interactive --system-prompt --append-system-prompt --output-style
         -s --sandbox --sandbox-image --approval-mode --channel --allowed-mcp-server-names
         --disable-mcp-server --mcp-config --allowed-tools -e --extensions
         --include-directories --add-dir --openai-logging-dir --openai-api-key
         --openai-base-url --input-format -o --output-format --json-fd --json-file
         --json-schema --input-file --session-id --worktree --max-session-turns --max-wall-time
         --max-tool-calls --max-subagent-depth --core-tools --exclude-tools
         --disabled-slash-commands --auth-type"
        }
        ToolKind::Pi => {
            "--provider --model --api-key --system-prompt --append-system-prompt --mode
         --session-dir --agent-dir --name -n --models --tools -t --exclude-tools -xt --thinking
         --extension -e --skill --prompt-template --theme --use-theme --tui-mode"
        }
    }
}

// Only the first positional can select a command. A later argument may be
// a prompt or an option value, even when its spelling matches a command.
fn command_position<'a>(args: &'a [OsString], value_options: &str) -> Option<(usize, &'a str)> {
    let mut args = args.iter().enumerate().peekable();
    while let Some((index, arg)) = args.next() {
        let text = arg.to_str()?;
        if text == "--" {
            return None;
        }
        if !text.starts_with('-') || text == "-" {
            return Some((index, text));
        }
        if value_options
            .split_ascii_whitespace()
            .any(|option| option == text)
            && args.peek().is_some_and(|(_, value)| {
                *value == "-" || !value.as_encoded_bytes().starts_with(b"-")
            })
        {
            args.next();
        }
    }
    None
}

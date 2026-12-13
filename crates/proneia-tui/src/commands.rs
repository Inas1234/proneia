//! Slash commands: parsing and completion.

/// A command typed at the prompt. The CLI acts on these; `/help` and
/// `/mode` are handled by the UI itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    /// `/model` lists models; `/model <provider:model>` switches.
    Model(Option<String>),
    /// `/cap <n>`: set the chain cap.
    Cap(u32),
    Notes,
    /// `/new`: end this session and start a fresh one with the same model.
    New,
    Undo,
    Stats,
    /// `/login` opens the provider picker; `/login <provider> [secret]` signs in.
    Login(Option<String>),
    /// `/think` opens the thinking picker; `/think <off|low|medium|high|auto>`
    /// sets the effort, and `/think show|hide` toggles the reasoning display.
    Think(Option<String>),
    /// `/mode` opens the mode picker; `/mode <ask|auto|bypass>` switches.
    /// Handled by the UI itself, never returned to the CLI.
    Mode(Option<String>),
    Help,
    Quit,
    /// A command registered by an extension or plugin.
    Extension {
        name: String,
        args: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: String,
    /// Argument hint, e.g. `<n>`.
    pub args: String,
    pub about: String,
    /// Also offered after other text, not only at the start of the input
    /// (skills: `/name` anywhere in a message brings the skill along).
    pub inline: bool,
}

impl CommandSpec {
    pub fn new(name: &str, args: &str, about: &str) -> Self {
        Self {
            name: name.into(),
            args: args.into(),
            about: about.into(),
            inline: false,
        }
    }

    /// Offer it anywhere in a message, see [`CommandSpec::inline`].
    pub fn inline(mut self) -> Self {
        self.inline = true;
        self
    }
}

pub fn builtins() -> Vec<CommandSpec> {
    vec![
        CommandSpec::new("model", "[provider:model]", "Show or switch the model"),
        CommandSpec::new("cap", "<n>", "Set the most steps a chain may have"),
        CommandSpec::new("new", "", "Start a new session (the conversation starts over)"),
        CommandSpec::new("notes", "", "Show the notes learned from surprises"),
        CommandSpec::new("undo", "", "Roll the workspace back to the last checkpoint"),
        CommandSpec::new(
            "stats",
            "",
            "Show turns, savings and tokens for this session",
        ),
        CommandSpec::new("login", "[provider]", "Choose a provider and sign in"),
        CommandSpec::new("think", "[level]", "Set thinking effort and display"),
        CommandSpec::new("mode", "[ask|auto|bypass]", "Choose when Proneia asks before acting"),
        CommandSpec::new("help", "", "List commands and keys"),
        CommandSpec::new("quit", "", "Leave Proneia"),
    ]
}

/// Parse a line starting with `/`. Errors are messages for the user.
pub fn parse(line: &str, extensions: &[CommandSpec]) -> Result<UiCommand, String> {
    let body = line.trim().trim_start_matches('/');
    let (name, args) = match body.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (body, ""),
    };
    let no_args = |cmd: UiCommand| {
        if args.is_empty() {
            Ok(cmd)
        } else {
            Err(format!("/{name} takes no arguments"))
        }
    };
    match name {
        "model" | "m" => Ok(UiCommand::Model(if args.is_empty() {
            None
        } else {
            Some(args.to_owned())
        })),
        "cap" => match args.parse::<u32>() {
            Ok(n) if (1..=64).contains(&n) => Ok(UiCommand::Cap(n)),
            Ok(_) => Err("The chain cap must be between 1 and 64.".into()),
            Err(_) if args.is_empty() => Err("Give a number: /cap 8".into()),
            Err(_) => Err(format!("`{args}` is not a number. Example: /cap 8")),
        },
        "notes" => no_args(UiCommand::Notes),
        "new" => no_args(UiCommand::New),
        "undo" => no_args(UiCommand::Undo),
        "stats" => no_args(UiCommand::Stats),
        "login" => Ok(UiCommand::Login(if args.is_empty() { None } else { Some(args.to_owned()) })),
        "think" | "thinking" => Ok(UiCommand::Think(if args.is_empty() { None } else { Some(args.to_owned()) })),
        "mode" => Ok(UiCommand::Mode(if args.is_empty() { None } else { Some(args.to_owned()) })),
        "help" | "?" => Ok(UiCommand::Help),
        "quit" | "exit" | "q" => no_args(UiCommand::Quit),
        "" => Err("Type a command name after /. /help lists them.".into()),
        other => {
            if extensions.iter().any(|c| c.name == other) {
                Ok(UiCommand::Extension {
                    name: other.to_owned(),
                    args: args.to_owned(),
                })
            } else {
                Err(format!("Unknown command /{other}. /help lists commands."))
            }
        }
    }
}

/// Commands whose name starts with what was typed after `/`, while the
/// user is still typing the name (no space yet). A name typed in full
/// comes first, so `/mode` and Enter runs `/mode`, not `/model`.
pub fn complete<'a>(input: &str, all: &'a [CommandSpec]) -> Vec<&'a CommandSpec> {
    complete_at(input, input.len(), all).1
}

/// The `/word` being typed at `cursor`, anywhere in the input: the byte
/// index of its `/`, and the commands whose name starts with what follows.
/// At the start of the input every command matches; after other text only
/// the [`inline`](CommandSpec::inline) ones, since the rest only run alone.
/// Nothing while the cursor sits inside a word or the word is a path.
pub fn complete_at<'a>(text: &str, cursor: usize, all: &'a [CommandSpec]) -> (usize, Vec<&'a CommandSpec>) {
    let none = (cursor, Vec::new());
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return none;
    }
    if text[cursor..].chars().next().is_some_and(|c| !c.is_whitespace()) {
        return none;
    }
    let before = &text[..cursor];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let Some(body) = before[start..].strip_prefix('/') else {
        return none;
    };
    if body.contains('/') {
        return none;
    }
    let first = before[..start].trim().is_empty();
    let mut hits: Vec<&CommandSpec> =
        all.iter().filter(|c| (first || c.inline) && c.name.starts_with(body)).collect();
    hits.sort_by_key(|c| c.name != body);
    (start, hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_builtins_and_extensions() {
        let ext = vec![CommandSpec::new("deploy", "", "Deploy")];
        assert_eq!(parse("/cap 10", &ext), Ok(UiCommand::Cap(10)));
        assert_eq!(parse("/model", &ext), Ok(UiCommand::Model(None)));
        assert_eq!(
            parse("/model openai:gpt-5", &ext),
            Ok(UiCommand::Model(Some("openai:gpt-5".into())))
        );
        assert_eq!(
            parse("/deploy prod", &ext),
            Ok(UiCommand::Extension {
                name: "deploy".into(),
                args: "prod".into()
            })
        );
        assert_eq!(parse("/q", &ext), Ok(UiCommand::Quit));
        assert_eq!(parse("/new", &ext), Ok(UiCommand::New));
        assert!(parse("/new x", &ext).is_err());
        assert_eq!(parse("/mode", &ext), Ok(UiCommand::Mode(None)));
        assert_eq!(parse("/mode auto", &ext), Ok(UiCommand::Mode(Some("auto".into()))));
    }

    #[test]
    fn mode_is_a_builtin() {
        let all = builtins();
        let mode = all.iter().find(|c| c.name == "mode").expect("mode");
        assert_eq!(
            mode,
            &CommandSpec::new("mode", "[ask|auto|bypass]", "Choose when Proneia asks before acting")
        );
    }

    #[test]
    fn errors_say_how_to_fix() {
        assert_eq!(parse("/cap", &[]).unwrap_err(), "Give a number: /cap 8");
        assert!(parse("/cap x", &[]).unwrap_err().contains("not a number"));
        assert!(
            parse("/cap 0", &[])
                .unwrap_err()
                .contains("between 1 and 64")
        );
        assert!(parse("/nope", &[]).unwrap_err().contains("/help"));
        assert!(
            parse("/undo now", &[])
                .unwrap_err()
                .contains("takes no arguments")
        );
    }

    #[test]
    fn completion_filters_by_prefix() {
        let all = builtins();
        let names: Vec<_> = complete("/s", &all)
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["stats"]);
        assert_eq!(complete("/", &all).len(), all.len());
        assert!(complete("/cap 3", &all).is_empty());
        assert!(complete("hello", &all).is_empty());
        let names = |input: &str| -> Vec<String> {
            complete(input, &all).iter().map(|c| c.name.clone()).collect()
        };
        assert_eq!(names("/mode"), vec!["mode", "model"]);
        assert_eq!(names("/mo"), vec!["model", "mode"]);
    }

    #[test]
    fn completion_works_mid_message_for_inline_commands() {
        let mut all = builtins();
        all.push(CommandSpec::new("review", "[task]", "skill").inline());
        all.push(CommandSpec::new("mcp", "", "connectors"));
        let at = |t: &str, c: usize| -> (usize, Vec<String>) {
            let (s, h) = complete_at(t, c, &all);
            (s, h.iter().map(|c| c.name.clone()).collect())
        };
        assert_eq!(at("please /re", 10), (7, vec!["review".to_string()]));
        assert_eq!(at("line\n/re", 8), (5, vec!["review".to_string()]));
        // Built-ins and extension commands only at the start.
        assert!(at("please /m", 9).1.is_empty());
        assert_eq!(at("/m", 2).1, vec!["model", "mode", "mcp"]);
        // Cursor inside a word, a path, or a finished word: nothing.
        assert!(at("please /rev x", 9).1.is_empty());
        assert!(at("see /src/re", 11).1.is_empty());
        assert_eq!(at("/re more", 3), (0, vec!["review".to_string()]));
        assert!(at("please /review ", 15).1.is_empty());
    }
}

//! Command declarations, parsing and dispatch. Independent of HTTP.

use lynx_core::{Binder, Error, Inject, RequestContext, Result, Services, binder};
use std::collections::{BTreeMap, HashMap};

pub const OK: i32 = 0;
pub const FAILURE: i32 = 1;
pub const USAGE: i32 = 2;
pub const NOT_FOUND: i32 = 127;

/// What a command receives. Services are named as further parameters of the handler.
pub struct Input {
    pub ctx: RequestContext,
    values: HashMap<String, String>,
    flags: Vec<String>,
}

impl Input {
    /// A declared argument or option. Absent only when optional and not given.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn required(&self, name: &str) -> Result<&str> {
        self.value(name)
            .ok_or_else(|| Error::internal(format!("\"{name}\" was not declared as required")))
    }

    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
}

struct Argument {
    name: &'static str,
    required: bool,
    about: String,
}

struct Opt {
    name: &'static str,
    short: Option<char>,
    takes_value: bool,
    default: Option<String>,
    about: String,
}

#[derive(Clone, Copy)]
enum Declared {
    Nothing,
    Argument,
    Opt,
}

pub struct Command {
    pub name: String,
    pub module: &'static str,
    pub description: String,
    arguments: Vec<Argument>,
    options: Vec<Opt>,
    last: Declared,
    handler: Binder<Input, Result<()>>,
}

impl Command {
    pub fn describe(&mut self, text: impl Into<String>) -> &mut Self {
        self.description = text.into();
        self
    }

    pub fn argument(&mut self, name: &'static str, required: bool) -> &mut Self {
        self.arguments.push(Argument {
            name,
            required,
            about: String::new(),
        });
        self.last = Declared::Argument;
        self
    }

    pub fn option(&mut self, name: &'static str, short: Option<char>, default: Option<&str>) -> &mut Self {
        self.options.push(Opt {
            name,
            short,
            takes_value: true,
            default: default.map(str::to_owned),
            about: String::new(),
        });
        self.last = Declared::Opt;
        self
    }

    pub fn flag(&mut self, name: &'static str, short: Option<char>) -> &mut Self {
        self.options.push(Opt {
            name,
            short,
            takes_value: false,
            default: None,
            about: String::new(),
        });
        self.last = Declared::Opt;
        self
    }

    /// Describes the argument or option declared just before, for `--help`.
    /// Before any of them it describes the command, as `describe` does.
    pub fn about(&mut self, text: impl Into<String>) -> &mut Self {
        let text = text.into();
        match self.last {
            Declared::Nothing => self.description = text,
            Declared::Argument => {
                if let Some(argument) = self.arguments.last_mut() {
                    argument.about = text;
                }
            }
            Declared::Opt => {
                if let Some(option) = self.options.last_mut() {
                    option.about = text;
                }
            }
        }
        self
    }

    // `--help` and `-h` belong to the command when it declares them itself.
    fn asks_for_help(&self, args: &[String]) -> bool {
        let mut args = args.iter().take_while(|a| *a != "--");
        args.any(|a| {
            (a == "--help" && !self.options.iter().any(|o| o.name == "help"))
                || (a == "-h" && !self.options.iter().any(|o| o.short == Some('h')))
        })
    }

    /// What `--help` prints.
    pub fn usage(&self) -> String {
        let mut line = format!("Usage: {}", self.name);
        if !self.options.is_empty() {
            line.push_str(" [options]");
        }
        for argument in &self.arguments {
            if argument.required {
                line.push_str(&format!(" <{}>", argument.name));
            } else {
                line.push_str(&format!(" [{}]", argument.name));
            }
        }
        let mut text = String::new();
        if !self.description.is_empty() {
            text.push_str(&self.description);
            text.push_str("\n\n");
        }
        text.push_str(&line);
        text.push('\n');

        let rows = |rows: Vec<(String, String)>, text: &mut String| {
            let width = rows.iter().map(|(left, _)| left.chars().count()).max().unwrap_or(0);
            for (left, right) in rows {
                let line = format!("  {left:<width$}  {right}");
                text.push_str(line.trim_end());
                text.push('\n');
            }
        };
        if !self.arguments.is_empty() {
            text.push_str("\nArguments:\n");
            let list = self.arguments.iter().map(|a| {
                let about = match (a.required, a.about.is_empty()) {
                    (true, _) => a.about.clone(),
                    (false, true) => "(optional)".to_owned(),
                    (false, false) => format!("{} (optional)", a.about),
                };
                (a.name.to_owned(), about)
            });
            rows(list.collect(), &mut text);
        }
        if !self.options.is_empty() {
            text.push_str("\nOptions:\n");
            let list = self.options.iter().map(|o| {
                let short = o.short.map(|s| format!("-{s}, ")).unwrap_or_else(|| "    ".to_owned());
                let value = if o.takes_value {
                    format!(" <{}>", o.name)
                } else {
                    String::new()
                };
                let mut about = o.about.clone();
                if let Some(default) = &o.default {
                    if !about.is_empty() {
                        about.push(' ');
                    }
                    about.push_str(&format!("[default: {default}]"));
                }
                (format!("{short}--{}{value}", o.name), about)
            });
            rows(list.collect(), &mut text);
        }
        text
    }

    fn unknown_option(&self, given: &str) -> String {
        let names = self.options.iter().map(|o| o.name);
        match suggest(given, names).as_slice() {
            [] => format!("unknown option --{given}"),
            found => format!("unknown option --{given}; did you mean {}?", or_list(found, "--")),
        }
    }

    // No abbreviations, and an option never swallows something that looks like another option.
    fn parse(&self, args: &[String]) -> std::result::Result<(HashMap<String, String>, Vec<String>), String> {
        let mut values: HashMap<String, String> = self
            .options
            .iter()
            .filter_map(|o| Some((o.name.to_owned(), o.default.clone()?)))
            .collect();
        let mut flags = Vec::new();
        let mut positional = Vec::new();
        let mut args = args.iter();
        let mut only_positional = false;

        let value_for = |name: &str, args: &mut std::slice::Iter<'_, String>| match args.next() {
            Some(v) if !v.starts_with('-') => Ok(v.clone()),
            _ => Err(format!("--{name} needs a value")),
        };

        while let Some(arg) = args.next() {
            if only_positional || arg == "-" || !arg.starts_with('-') {
                positional.push(arg.clone());
            } else if arg == "--" {
                only_positional = true;
            } else if let Some(long) = arg.strip_prefix("--") {
                let (name, attached) = match long.split_once('=') {
                    Some((n, v)) => (n, Some(v.to_owned())),
                    None => (long, None),
                };
                let option = self
                    .options
                    .iter()
                    .find(|o| o.name == name)
                    .ok_or_else(|| self.unknown_option(name))?;
                if option.takes_value {
                    let value = match attached {
                        Some(v) => v,
                        None => value_for(name, &mut args)?,
                    };
                    values.insert(name.to_owned(), value);
                } else if attached.is_some() {
                    return Err(format!("--{name} takes no value"));
                } else {
                    flags.push(name.to_owned());
                }
            } else {
                let mut letters = arg[1..].chars();
                while let Some(letter) = letters.next() {
                    let option = self
                        .options
                        .iter()
                        .find(|o| o.short == Some(letter))
                        .ok_or(format!("unknown option -{letter}"))?;
                    if option.takes_value {
                        let rest: String = letters.collect();
                        let value = if rest.is_empty() {
                            value_for(option.name, &mut args)?
                        } else {
                            rest
                        };
                        values.insert(option.name.to_owned(), value);
                        break;
                    }
                    flags.push(option.name.to_owned());
                }
            }
        }

        if positional.len() > self.arguments.len() {
            return Err("too many arguments".to_owned());
        }
        let mut positional = positional.into_iter();
        for argument in &self.arguments {
            match positional.next() {
                Some(value) => {
                    values.insert(argument.name.to_owned(), value);
                }
                None if argument.required => return Err(format!("missing argument <{}>", argument.name)),
                None => {}
            }
        }
        Ok((values, flags))
    }
}

#[derive(Default)]
pub struct Commands {
    commands: BTreeMap<String, Command>,
}

impl Commands {
    pub fn add<Args>(
        &mut self,
        name: &str,
        module: &'static str,
        handler: impl Inject<Input, Result<()>, Args>,
    ) -> Result<&mut Command> {
        if let Some(existing) = self.commands.get(name) {
            return Err(Error::boot(format!(
                "command \"{name}\" is declared by both {} and {module}",
                existing.module
            )));
        }
        Ok(self.commands.entry(name.to_owned()).or_insert(Command {
            name: name.to_owned(),
            module,
            description: String::new(),
            arguments: Vec::new(),
            options: Vec::new(),
            last: Declared::Nothing,
            handler: binder(handler),
        }))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Command> {
        self.commands.values()
    }

    /// Fails if any command needs a service that is not registered.
    pub fn check(&self, services: &Services) -> Result<()> {
        for command in self.iter() {
            (command.handler)(services)
                .map_err(|e| Error::boot(format!("command {} (module {}): {e}", command.name, command.module)))?;
        }
        Ok(())
    }

    /// Whether `args` names a command and is understood by it. Nothing runs.
    pub fn accepts(&self, args: &[String]) -> Result<()> {
        let Some((name, rest)) = args.split_first() else {
            return Err(Error::boot("no command was named"));
        };
        let command = self.commands.get(name);
        let command = command.ok_or_else(|| Error::boot(self.no_command(name)))?;
        let parsed = command.parse(rest);
        parsed.map(drop).map_err(|e| Error::boot(format!("{name}: {e}")))
    }

    /// Every command with its description, in name order.
    pub fn list(&self) -> String {
        let width = self.iter().map(|c| c.name.chars().count()).max().unwrap_or(0).max(18);
        let mut text = String::new();
        for command in self.iter() {
            let line = format!("  {:<width$} {}", command.name, command.description);
            text.push_str(line.trim_end());
            text.push('\n');
        }
        text
    }

    fn no_command(&self, name: &str) -> String {
        match suggest(name, self.commands.keys().map(String::as_str)).as_slice() {
            [] => format!("No command \"{name}\"."),
            found => format!("No command \"{name}\". Did you mean {}?", or_list(found, "")),
        }
    }

    /// Runs `args[0]` and returns the exit code.
    pub async fn dispatch(&self, args: &[String], services: Services) -> i32 {
        let Some((name, rest)) = args.split_first() else {
            print!("{}", self.list());
            return OK;
        };
        if name == "help" && !self.commands.contains_key("help") {
            return match rest {
                [] => {
                    print!("{}", self.list());
                    OK
                }
                [wanted] => match self.commands.get(wanted) {
                    Some(command) => {
                        print!("{}", command.usage());
                        OK
                    }
                    None => {
                        eprintln!("{}", self.no_command(wanted));
                        NOT_FOUND
                    }
                },
                _ => {
                    eprintln!("help: name one command");
                    USAGE
                }
            };
        }
        let Some(command) = self.commands.get(name) else {
            eprintln!("{}", self.no_command(name));
            return NOT_FOUND;
        };
        if command.asks_for_help(rest) {
            print!("{}", command.usage());
            return OK;
        }
        let (values, flags) = match command.parse(rest) {
            Ok(parsed) => parsed,
            Err(problem) => {
                eprintln!("{name}: {problem}");
                return USAGE;
            }
        };
        let input = Input {
            ctx: RequestContext::new(),
            values,
            flags,
        };
        let outcome = match (command.handler)(&services) {
            Ok(handler) => handler(input).await,
            Err(error) => Err(error),
        };
        match outcome {
            Ok(()) => OK,
            Err(error) => {
                eprintln!("{name}: {error}");
                FAILURE
            }
        }
    }
}

// Up to three names close to `given`: a small edit distance, or one contains the other.
fn suggest<'a>(given: &str, names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let given = given.to_lowercase();
    if given.is_empty() {
        return Vec::new();
    }
    let allowed = (given.chars().count() / 3).clamp(1, 3);
    let mut close: Vec<(usize, &str)> = names
        .filter_map(|name| {
            let lower = name.to_lowercase();
            let distance = edits(&given, &lower);
            let near = distance <= allowed
                || (given.chars().count() >= 3 && (lower.contains(&given) || lower.starts_with(&given)));
            near.then_some((distance, name))
        })
        .collect();
    close.sort();
    close.into_iter().take(3).map(|(_, name)| name.to_owned()).collect()
}

fn edits(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == *y {
                previous
            } else {
                1 + previous.min(above).min(row[j])
            };
            previous = above;
        }
    }
    row[b.len()]
}

fn or_list(names: &[String], prefix: &str) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("\"{prefix}{n}\"")).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_command() -> Commands {
        let mut commands = Commands::default();
        commands
            .add("sync", "Test", |_: Input| async { Ok(()) })
            .unwrap()
            .argument("since", false)
            .about("First day to sync")
            .option("limit", Some('l'), Some("25"))
            .about("Rows per batch")
            .flag("dry-run", Some('d'));
        commands
    }

    fn parse(line: &str) -> std::result::Result<(HashMap<String, String>, Vec<String>), String> {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        sync_command().commands["sync"].parse(&args)
    }

    #[test]
    fn bundled_short_options_and_attached_values() {
        let (values, flags) = parse("2026-01-01 -dl5").unwrap();

        assert_eq!(values["since"], "2026-01-01");
        assert_eq!(values["limit"], "5");
        assert_eq!(flags, ["dry-run"]);
    }

    #[test]
    fn abbreviations_and_swallowed_options_are_refused() {
        assert!(parse("--lim=5").is_err());
        assert!(parse("--limit --dry-run").is_err());
        assert!(parse("a b").is_err());
    }

    #[tokio::test]
    async fn exit_codes() {
        let commands = sync_command();
        let run = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            let commands = &commands;
            async move { commands.dispatch(&args, Services::default()).await }
        };

        assert_eq!(run("sync").await, OK);
        assert_eq!(run("sync --nope").await, USAGE);
        assert_eq!(run("synk").await, NOT_FOUND);

        let line = |line: &str| line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert!(commands.accepts(&line("sync --limit 5")).is_ok());
        assert!(commands.accepts(&line("sync --nope")).is_err());
        assert!(commands.accepts(&line("synk")).is_err());
    }

    #[test]
    fn usage_lists_arguments_options_and_defaults() {
        let commands = sync_command();
        let usage = commands.commands["sync"].usage();

        assert!(usage.contains("Usage: sync [options] [since]"), "{usage}");
        assert!(usage.contains("since  First day to sync (optional)"), "{usage}");
        assert!(
            usage.contains("-l, --limit <limit>  Rows per batch [default: 25]"),
            "{usage}"
        );
        assert!(
            usage.contains(
                "-d, --dry-run
"
            ),
            "{usage}"
        );
    }

    #[test]
    fn help_is_the_commands_own_when_it_declares_it() {
        let mut commands = Commands::default();
        commands
            .add("own", "Test", |_: Input| async { Ok(()) })
            .unwrap()
            .flag("help", None)
            .flag("hidden", Some('h'));
        let own = &commands.commands["own"];
        let line = |line: &str| line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();

        assert!(!own.asks_for_help(&line("--help -h")));
        assert!(sync_command().commands["sync"].asks_for_help(&line("-h")));
        assert!(!sync_command().commands["sync"].asks_for_help(&line("-- --help")));
    }

    #[test]
    fn near_names_are_suggested() {
        let commands = sync_command();
        let mut more = Commands::default();
        for name in ["migrate", "migrate:fresh", "make:model", "cache:clear"] {
            more.add(name, "Test", |_: Input| async { Ok(()) }).unwrap();
        }

        assert_eq!(
            more.no_command("migrat"),
            "No command \"migrat\". Did you mean \"migrate\" or \"migrate:fresh\"?"
        );
        assert_eq!(
            more.no_command("cache:claer"),
            "No command \"cache:claer\". Did you mean \"cache:clear\"?"
        );
        assert_eq!(more.no_command("zzz"), "No command \"zzz\".");
        assert_eq!(
            commands.commands["sync"].unknown_option("limt"),
            "unknown option --limt; did you mean \"--limit\"?"
        );
        assert_eq!(edits("kitten", "sitting"), 3);
    }

    #[tokio::test]
    async fn help_exits_cleanly() {
        let commands = sync_command();
        let line = |line: &str| line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();

        assert_eq!(commands.dispatch(&line("sync --help"), Services::default()).await, OK);
        assert_eq!(commands.dispatch(&line("help sync"), Services::default()).await, OK);
        assert_eq!(commands.dispatch(&line("help"), Services::default()).await, OK);
        assert_eq!(
            commands.dispatch(&line("help nope"), Services::default()).await,
            NOT_FOUND
        );
        assert_eq!(commands.dispatch(&line("help a b"), Services::default()).await, USAGE);
    }
}

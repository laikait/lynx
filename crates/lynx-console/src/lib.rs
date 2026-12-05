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
}

struct Opt {
    name: &'static str,
    short: Option<char>,
    takes_value: bool,
    default: Option<String>,
}

pub struct Command {
    pub name: String,
    pub module: &'static str,
    pub description: String,
    arguments: Vec<Argument>,
    options: Vec<Opt>,
    handler: Binder<Input, Result<()>>,
}

impl Command {
    pub fn describe(&mut self, text: impl Into<String>) -> &mut Self {
        self.description = text.into();
        self
    }

    pub fn argument(&mut self, name: &'static str, required: bool) -> &mut Self {
        self.arguments.push(Argument { name, required });
        self
    }

    pub fn option(&mut self, name: &'static str, short: Option<char>, default: Option<&str>) -> &mut Self {
        self.options.push(Opt {
            name,
            short,
            takes_value: true,
            default: default.map(str::to_owned),
        });
        self
    }

    pub fn flag(&mut self, name: &'static str, short: Option<char>) -> &mut Self {
        self.options.push(Opt {
            name,
            short,
            takes_value: false,
            default: None,
        });
        self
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
                    .ok_or(format!("unknown option --{name}"))?;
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
        let command = command.ok_or_else(|| Error::boot(format!("there is no command \"{name}\"")))?;
        let parsed = command.parse(rest);
        parsed.map(drop).map_err(|e| Error::boot(format!("{name}: {e}")))
    }

    /// Runs `args[0]` and returns the exit code.
    pub async fn dispatch(&self, args: &[String], services: Services) -> i32 {
        let Some((name, rest)) = args.split_first() else {
            for command in self.iter() {
                println!("  {:<18} {}", command.name, command.description);
            }
            return OK;
        };
        let Some(command) = self.commands.get(name) else {
            eprintln!("No command \"{name}\".");
            return NOT_FOUND;
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_command() -> Commands {
        let mut commands = Commands::default();
        commands
            .add("sync", "Test", |_: Input| async { Ok(()) })
            .unwrap()
            .argument("since", false)
            .option("limit", Some('l'), Some("25"))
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
}

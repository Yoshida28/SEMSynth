use crate::{Config, Operation, Result, cli, generate, output::Mode};
use rustyline::{
    Context, Editor, Helper,
    completion::{Completer, Pair},
    error::ReadlineError,
    highlight::Highlighter,
    hint::Hinter,
    validate::Validator,
};
use std::{
    ffi::OsString,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

const COMMANDS: &[(&str, &str)] = &[
    (
        "/open",
        "INPUT.gds                       Select a layout and print its structure",
    ),
    (
        "/config",
        "CONFIG.json                     Load settings and edits from a config",
    ),
    (
        "/status",
        "                                Show settings and pending edits",
    ),
    (
        "/connect",
        "AX AY BX BY WIDTH               Queue a verified bridge",
    ),
    (
        "/disconnect",
        "AX AY BX BY X0 Y0 X1 Y1          Queue a verified cut",
    ),
    (
        "/add",
        "X0 Y0 X1 Y1                     Queue a material rectangle",
    ),
    (
        "/remove",
        "X0 Y0 X1 Y1                     Queue a removal rectangle",
    ),
    (
        "/undo",
        "                                Remove the last edit",
    ),
    (
        "/clear",
        "                                Clear all pending edits",
    ),
    (
        "/fit",
        "on|off                          Fit the selected layer or use the configured field",
    ),
    (
        "/whole",
        "                                Render one whole-field image per channel",
    ),
    (
        "/patches",
        "N                               Render exactly N patches per channel",
    ),
    (
        "/grid",
        "                                Use the configured patch size and grid",
    ),
    (
        "/induce",
        "NEW.gds                         Write the edited layout",
    ),
    (
        "/render",
        "NEW_DIR                         Render the input as supplied",
    ),
    (
        "/run",
        "NEW_DIR                         Write the edited layout, image pairs, and masks",
    ),
    ("/help", "                                Show commands"),
    ("/quit", "                                End the session"),
];

struct SlashCommands;

impl Helper for SlashCommands {}
impl Highlighter for SlashCommands {}
impl Validator for SlashCommands {}
impl Hinter for SlashCommands {
    type Hint = String;
}

impl Completer for SlashCommands {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos];
        let matches = COMMANDS
            .iter()
            .filter(|(name, _)| prefix.starts_with('/') && name.starts_with(prefix))
            .map(|(name, _)| Pair {
                display: (*name).into(),
                replacement: format!("{name} "),
            })
            .collect();
        Ok((0, matches))
    }
}

#[derive(Default)]
struct Session {
    input: Option<PathBuf>,
    config: Option<(PathBuf, Config)>,
}

impl Session {
    fn open(&mut self, path: &Path) -> Result<()> {
        cli::inspect(path)?;
        self.input = Some(path.to_owned());
        println!("Selected layout {}", path.display());
        Ok(())
    }

    fn load(&mut self, path: &Path) -> Result<()> {
        let config = cli::read_config(path)?;
        config.validate()?;
        println!(
            "Loaded {} (top {}, layer {}/{})",
            path.display(),
            config.top_cell,
            config.layer,
            config.datatype
        );
        self.config = Some((path.to_owned(), config));
        Ok(())
    }

    fn settings(&mut self) -> Result<&mut Config> {
        self.config
            .as_mut()
            .map(|(_, config)| config)
            .ok_or_else(|| "load a configuration with /config CONFIG.json".into())
    }

    fn status(&self) {
        if let Some(input) = &self.input {
            println!("Layout   {}", input.display());
        } else {
            println!("Layout   /open INPUT.gds");
        }
        let Some((path, config)) = &self.config else {
            println!("Config   /config CONFIG.json");
            return;
        };
        println!("Config   {}", path.display());
        println!(
            "Layer    {} · {}/{} · {} DBU/pixel",
            config.top_cell, config.layer, config.datatype, config.dbu_per_pixel
        );
        let view = if config.fit {
            "fit selected layer"
        } else {
            "configured field"
        };
        let output = match config.output {
            Mode::Grid => "configured grid".to_owned(),
            Mode::Whole => "one whole image".to_owned(),
            Mode::Patches(count) => format!("{count} patches"),
        };
        println!("Image    {view} · {output}");
        println!("{} pending edit(s)", config.defects.len());
        for (i, defect) in config.defects.iter().enumerate() {
            let command = match (defect.operation, defect.anchors_dbu.is_some()) {
                (Operation::Add, true) => "connect",
                (Operation::Remove, true) => "disconnect",
                (Operation::Add, false) => "add",
                (Operation::Remove, false) => "remove",
            };
            print!("  {}. {command} {:?}", i + 1, defect.rect_dbu);
            if let Some([a, b]) = defect.anchors_dbu {
                print!(" · {a:?} to {b:?}");
            }
            println!();
        }
    }

    fn execute(&mut self, line: &str) -> Result<bool> {
        let words = shlex::split(line).ok_or("invalid quoting in command")?;
        let Some((first, args)) = words.split_first() else {
            return Ok(true);
        };
        match (first.as_str(), args) {
            ("/quit", []) => return Ok(false),
            ("/help", []) => {
                for (command, description) in COMMANDS {
                    println!("  {command:13} {description}");
                }
            }
            ("/open", [path]) => self.open(Path::new(path))?,
            ("/config", [path]) => self.load(Path::new(path))?,
            ("/status", []) => self.status(),
            (command @ ("/add" | "/remove" | "/connect" | "/disconnect"), args) => {
                let flag = format!("--{}", &command[1..]);
                let values: Vec<_> = args.iter().map(OsString::from).collect();
                let mut rest = values.as_slice();
                let defect = cli::parse_defect(&flag, &mut rest)?;
                if !rest.is_empty() {
                    return Err(format!("unexpected argument after {command}").into());
                }
                let config = self.settings()?;
                config.defects.push(defect);
                if let Err(error) = config.validate() {
                    config.defects.pop();
                    return Err(error);
                }
                println!(
                    "Queued {} ({} pending)",
                    &command[1..],
                    config.defects.len()
                );
            }
            ("/undo", []) => {
                let config = self.settings()?;
                if config.defects.pop().is_some() {
                    println!("Removed last edit ({} pending)", config.defects.len());
                } else {
                    println!("No pending edits");
                }
            }
            ("/clear", []) => {
                self.settings()?.defects.clear();
                println!("Cleared pending edits");
            }
            ("/fit", [value]) if value == "on" || value == "off" => {
                self.settings()?.fit = value == "on";
                println!("Fit {value}");
            }
            ("/whole", []) => {
                self.settings()?.output = Mode::Whole;
                println!("One whole image per channel");
            }
            ("/patches", [count]) => {
                let count = count
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or("/patches requires a positive integer")?;
                self.settings()?.output = Mode::Patches(count);
                println!("{count} patches per channel");
            }
            ("/grid", []) => {
                self.settings()?.output = Mode::Grid;
                println!("Using the configured patch size and grid");
            }
            (command @ ("/induce" | "/render" | "/run"), [output]) => {
                let input = self
                    .input
                    .as_deref()
                    .ok_or("select a layout with /open INPUT.gds")?;
                let (_, config) = self
                    .config
                    .as_ref()
                    .ok_or("load a configuration with /config CONFIG.json")?;
                let output = Path::new(output);
                if command == "/induce" {
                    println!("Editing {}", input.display());
                    cli::induce(input, config, output)?;
                } else {
                    let mut config = config.clone();
                    if command == "/render" {
                        config.defects.clear();
                    }
                    println!("Rendering {}", input.display());
                    generate(input, config, output)?;
                }
            }
            _ => return Err(format!("unknown command or arguments: {first}. Type /help").into()),
        }
        Ok(true)
    }
}

pub fn run(input: Option<&Path>, config: Option<&Path>) -> Result<()> {
    let mut session = Session::default();
    let mut editor = Editor::with_helper(SlashCommands)?;
    if io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        println!("\x1b[1;36mSEM Workbench\x1b[0m");
    } else {
        println!("SEM Workbench");
    }
    println!("Type /help for commands. Tab completes commands. Use ↑ and ↓ for history.");
    if let Some(input) = input {
        session.open(input)?;
    }
    if let Some(config) = config {
        session.load(config)?;
    }
    loop {
        let count = session
            .config
            .as_ref()
            .map_or(0, |(_, config)| config.defects.len());
        let prompt = format!("sem[{count}] › ");
        match editor.readline(&prompt) {
            Ok(line) => {
                editor.add_history_entry(line.as_str())?;
                match session.execute(&line) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => eprintln!("{error}"),
                }
            }
            Err(ReadlineError::Interrupted) => {}
            Err(ReadlineError::Eof) => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

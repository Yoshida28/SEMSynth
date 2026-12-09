use crate::{Config, Defect, Operation, Result, generate, layout, output::Mode};
use gds21::GdsLibrary;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{BufWriter, IsTerminal, Write},
    path::Path,
};

const HELP: &str = "Usage:
  sem_synth interactive [INPUT.gds [CONFIG.json]]
  sem_synth inspect INPUT.gds
  sem_synth induce INPUT.gds CONFIG.json NEW.gds [DEFECT...]
  sem_synth render INPUT.gds CONFIG.json NEW_DIR [--whole | --patches N] [--fit]
  sem_synth run INPUT.gds CONFIG.json NEW_DIR [DEFECT...] [--whole | --patches N] [--fit]
  sem_synth INPUT.gds CONFIG.json NEW_DIR

interactive  Start a terminal session with /help and tab completion.
inspect  Show root cells, database units, and layer/datatype pairs.
induce   Apply defects and write a GDSII file.
render   Render the input as-is. The output contains matching image pairs and zero masks.
run      Apply defects and write defective.gds, paired PNGs, masks, and manifest.csv.

DEFECT can be repeated for induce and run:
  --add    X_MIN Y_MIN X_MAX Y_MAX
  --remove X_MIN Y_MIN X_MAX Y_MAX
  --connect AX AY BX BY WIDTH
  --disconnect AX AY BX BY X_MIN Y_MIN X_MAX Y_MAX
Choose anchor points inside the same selected layer's material.
Connect uses a horizontal or vertical bridge. Disconnect cuts the specified rectangle.
--whole writes one image per output channel. --patches N divides the same field into N tiles.
--fit renders the full selected layer at the configured DBU per pixel.
Coordinates are signed integers in top-cell GDSII database units.
When supplied, these flags replace the defects in CONFIG.json.
";

pub fn execute(args: &[OsString]) -> Result<()> {
    let Some((first, rest)) = args.split_first() else {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            return crate::session::run(None, None);
        }
        print!("{HELP}");
        return Ok(());
    };
    match (first.to_str(), rest) {
        (Some("-h" | "--help" | "help"), _) => {
            print!("{HELP}");
            Ok(())
        }
        (Some("interactive"), []) => crate::session::run(None, None),
        (Some("interactive"), [input]) => crate::session::run(Some(Path::new(input)), None),
        (Some("interactive"), [input, config]) => {
            crate::session::run(Some(Path::new(input)), Some(Path::new(config)))
        }
        (Some("inspect"), [input]) => inspect(Path::new(input)),
        (Some("render"), [input, config, output, flags @ ..]) => {
            let mut config = load_config(Path::new(config), flags, false, true)?;
            config.defects.clear();
            generate(Path::new(input), config, Path::new(output))
        }
        (Some(command @ ("induce" | "run")), [input, config, output, flags @ ..]) => {
            let config = load_config(Path::new(config), flags, true, command == "run")?;
            if command == "induce" {
                induce(Path::new(input), &config, Path::new(output))
            } else {
                generate(Path::new(input), config, Path::new(output))
            }
        }
        (Some("interactive" | "inspect" | "induce" | "render" | "run"), _) => {
            Err("invalid command arguments. Use sem_synth --help for usage".into())
        }
        (_, [config, output]) if !first.as_encoded_bytes().starts_with(b"-") => {
            let config = load_config(Path::new(config), &[], true, true)?;
            generate(Path::new(first), config, Path::new(output))
        }
        _ => Err("invalid command arguments. Use sem_synth --help for usage".into()),
    }
}

fn parse_numbers<const N: usize>(args: &mut &[OsString], flag: &str) -> Result<[i32; N]> {
    let (values, rest) = args
        .split_at_checked(N)
        .ok_or_else(|| format!("{flag} requires {N} integer arguments"))?;
    let mut result = [0; N];
    for (target, value) in result.iter_mut().zip(values) {
        *target = value
            .to_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("invalid integer for {flag}: {}", value.to_string_lossy()))?;
    }
    *args = rest;
    Ok(result)
}

fn bridge(a: [i32; 2], b: [i32; 2], width: i32) -> Result<[i32; 4]> {
    if width <= 0 || a == b || (a[0] != b[0] && a[1] != b[1]) {
        return Err(
            "--connect requires distinct horizontal or vertical anchors and a positive width"
                .into(),
        );
    }
    let span = |center: i32| -> Result<[i32; 2]> {
        let low = width / 2;
        let high = width - low;
        Ok([
            center
                .checked_sub(low)
                .ok_or("bridge exceeds GDSII coordinate range")?,
            center
                .checked_add(high)
                .ok_or("bridge exceeds GDSII coordinate range")?,
        ])
    };
    if a[1] == b[1] {
        let [lo, hi] = span(a[1])?;
        Ok([a[0].min(b[0]), lo, a[0].max(b[0]), hi])
    } else {
        let [lo, hi] = span(a[0])?;
        Ok([lo, a[1].min(b[1]), hi, a[1].max(b[1])])
    }
}

pub(crate) fn parse_defect(flag: &str, args: &mut &[OsString]) -> Result<Defect> {
    let defect = match flag {
        "--add" | "--remove" => Defect {
            operation: if flag == "--add" {
                Operation::Add
            } else {
                Operation::Remove
            },
            rect_dbu: parse_numbers(args, flag)?,
            anchors_dbu: None,
        },
        "--connect" => {
            let [ax, ay, bx, by, width] = parse_numbers(args, flag)?;
            let a = [ax, ay];
            let b = [bx, by];
            Defect {
                operation: Operation::Add,
                rect_dbu: bridge(a, b, width)?,
                anchors_dbu: Some([a, b]),
            }
        }
        "--disconnect" => {
            let [ax, ay, bx, by, x0, y0, x1, y1] = parse_numbers(args, flag)?;
            Defect {
                operation: Operation::Remove,
                rect_dbu: [x0, y0, x1, y1],
                anchors_dbu: Some([[ax, ay], [bx, by]]),
            }
        }
        _ => return Err(format!("unknown defect option {flag}").into()),
    };
    Ok(defect)
}

pub(crate) fn read_config(path: &Path) -> Result<Config> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn load_config(path: &Path, mut args: &[OsString], edits: bool, images: bool) -> Result<Config> {
    let mut config = read_config(path)?;
    let mut defects = Vec::new();
    let mut mode = None;
    while let Some((flag, rest)) = args.split_first() {
        args = rest;
        let flag = flag.to_str().ok_or("invalid option")?;
        match flag {
            "--add" | "--remove" | "--connect" | "--disconnect" if edits => {
                defects.push(parse_defect(flag, &mut args)?);
            }
            "--fit" if images => {
                config.fit = true;
            }
            "--whole" | "--patches" if images => {
                if mode.is_some() {
                    return Err("choose only one of --whole or --patches N".into());
                }
                mode = Some(if flag == "--whole" {
                    Mode::Whole
                } else {
                    let (value, rest) = args.split_first().ok_or("--patches requires a count")?;
                    args = rest;
                    Mode::Patches(
                        value
                            .to_str()
                            .and_then(|s| s.parse().ok())
                            .ok_or("--patches requires a positive integer count")?,
                    )
                });
            }
            _ => return Err(format!("unsupported option {flag} for this command").into()),
        }
    }
    if !defects.is_empty() {
        config.defects = defects;
    }
    if let Some(mode) = mode {
        config.output = mode;
    }
    Ok(config)
}

pub(crate) fn induce(input: &Path, config: &Config, output: &Path) -> Result<()> {
    config.validate()?;
    if config.defects.is_empty() {
        return Err(
            "induce requires at least one defect in CONFIG.json or on the command line".into(),
        );
    }
    let mut library = GdsLibrary::load(input)?;
    layout::edit(&mut library, config)?;
    let mut file = BufWriter::new(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)?,
    );
    library.write(&mut file)?;
    file.flush()?;
    println!("Wrote {}", output.display());
    Ok(())
}

pub(crate) fn inspect(input: &Path) -> Result<()> {
    let library = GdsLibrary::load(input)?;
    let elements = || library.structs.iter().flat_map(|cell| &cell.elems);
    let referenced: BTreeSet<_> = elements().filter_map(layout::reference).collect();
    let roots: BTreeSet<_> = library
        .structs
        .iter()
        .map(|cell| cell.name.as_str())
        .filter(|name| !referenced.contains(name))
        .collect();
    let layers: BTreeSet<_> = elements().filter_map(layout::layer_datatype).collect();
    let pairs = layers
        .iter()
        .map(|(layer, datatype)| format!("{layer}/{datatype}"));
    println!("Library: {}", library.name);
    println!("Database unit: {} nm/DBU", library.units.db_unit() * 1e9);
    println!(
        "Root cells: {}",
        roots.into_iter().collect::<Vec<_>>().join(", ")
    );
    println!(
        "Layer/datatype pairs: {}",
        pairs.collect::<Vec<_>>().join(", ")
    );
    Ok(())
}

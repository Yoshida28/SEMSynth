use gds21::{
    GdsArrayRef, GdsBoundary, GdsElement, GdsLibrary, GdsPoint, GdsStrans, GdsStruct, GdsStructRef,
};
use std::{fs, io::BufReader, path::Path, process::Command};

fn fixture(path: &Path) {
    let mut lib = GdsLibrary::new("TEST");
    let mut unit = GdsStruct::new("UNIT");
    for layer in [10, 11] {
        unit.elems.push(
            GdsBoundary {
                layer,
                datatype: 0,
                xy: GdsPoint::vec(&[(0, 0), (32, 0), (32, 16), (0, 16), (0, 0)]),
                ..Default::default()
            }
            .into(),
        );
    }
    let mut top = GdsStruct::new("TOP");
    top.elems.push(
        GdsStructRef {
            name: "UNIT".into(),
            xy: GdsPoint::new(16, 8),
            strans: Some(GdsStrans {
                angle: Some(90.),
                ..Default::default()
            }),
            ..Default::default()
        }
        .into(),
    );
    top.elems.push(
        GdsArrayRef {
            name: "UNIT".into(),
            xy: [
                GdsPoint::new(32, 8),
                GdsPoint::new(96, 8),
                GdsPoint::new(32, 40),
            ],
            cols: 2,
            rows: 1,
            ..Default::default()
        }
        .into(),
    );
    let mut other = GdsStruct::new("OTHER");
    other.elems.push(
        GdsStructRef {
            name: "UNIT".into(),
            ..Default::default()
        }
        .into(),
    );
    lib.structs.extend([unit, top, other]);
    lib.save(path).unwrap();
}

fn read_png(path: &Path) -> (usize, usize, Vec<u8>) {
    let mut reader = png::Decoder::new(BufReader::new(fs::File::open(path).unwrap()))
        .read_info()
        .unwrap();
    let mut buffer = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buffer).unwrap();
    (info.width as usize, info.height as usize, buffer)
}

fn png(path: &Path) -> Vec<u8> {
    let (width, height, buffer) = read_png(path);
    assert_eq!((width, height), (32, 32));
    buffer
}

#[test]
fn edits_hierarchical_gds_and_generates_aligned_patches() {
    let dir = std::env::temp_dir().join(format!("sem-synth-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let input = dir.join("input.gds");
    fixture(&input);
    let original = fs::read(&input).unwrap();
    let config = dir.join("config.json");
    fs::write(
        &config,
        r#"{
        "top_cell":"TOP", "layer":10, "datatype":0,
        "origin_dbu":[0,0], "grid":[3,2], "patch_px":32, "dbu_per_pixel":1,
        "defects":[
            {"operation":"remove", "rect_dbu":[4,12,12,18]},
            {"operation":"add", "rect_dbu":[24,9,36,12]},
            {"operation":"remove", "rect_dbu":[68,12,76,18]}
        ], "seed":42
    }"#,
    )
    .unwrap();
    let run = |input: &Path, output: &Path| {
        let result = Command::new(env!("CARGO_BIN_EXE_sem_synth"))
            .arg(input)
            .arg(&config)
            .arg(output)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let output = dir.join("dataset");
    run(&input, &output);
    assert_eq!(fs::read(&input).unwrap(), original);
    let modified = GdsLibrary::load(output.join("defective.gds")).unwrap();
    let unit = modified
        .structs
        .iter()
        .find(|cell| cell.name == "UNIT")
        .unwrap();
    assert_eq!(unit.elems.len(), 2);
    let stripped = modified
        .structs
        .iter()
        .find(|cell| cell.name.starts_with("SEM_"))
        .unwrap();
    assert!(matches!(&stripped.elems[..], [GdsElement::GdsBoundary(b)] if b.layer == 11));
    let manifest = fs::read_to_string(output.join("manifest.csv")).unwrap();
    assert_eq!(manifest.lines().count(), 7);
    let mask = png(&output.join("mask/0_0.png"));
    assert_eq!(mask.iter().filter(|&&v| v == 255).count(), 48 + 24);
    assert_eq!(mask[(31 - 14) * 32 + 7], 255);
    assert_eq!(mask[(31 - 20) * 32 + 7], 0);
    assert!(png(&output.join("mask/1_0.png")).iter().all(|&v| v == 0));
    assert_eq!(
        png(&output.join("mask/2_0.png"))
            .iter()
            .filter(|&&v| v == 255)
            .count(),
        48
    );
    assert_eq!(
        png(&output.join("clean/1_1.png")),
        png(&output.join("sem/1_1.png"))
    );
    assert_ne!(
        png(&output.join("clean/0_0.png")),
        png(&output.join("sem/0_0.png"))
    );
    run(&input, &dir.join("repeat"));
    assert_eq!(
        fs::read(output.join("sem/0_0.png")).unwrap(),
        fs::read(dir.join("repeat/sem/0_0.png")).unwrap()
    );
    let mut control: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    control["defects"] = serde_json::json!([]);
    fs::write(&config, serde_json::to_vec(&control).unwrap()).unwrap();
    let roundtrip = dir.join("roundtrip");
    run(&output.join("defective.gds"), &roundtrip);
    for row in 0..2 {
        for col in 0..3 {
            let name = format!("{col}_{row}.png");
            let reloaded = png(&roundtrip.join("sem").join(&name));
            assert_eq!(
                reloaded,
                png(&output.join("sem").join(&name)),
                "edited layout changed after reloading {name}"
            );
            assert_eq!(reloaded, png(&roundtrip.join("clean").join(&name)));
            assert!(
                png(&roundtrip.join("mask").join(&name))
                    .iter()
                    .all(|&v| v == 0)
            );
        }
    }
    assert!(
        fs::read_to_string(roundtrip.join("manifest.csv"))
            .unwrap()
            .lines()
            .skip(1)
            .all(|line| line.split(',').nth(7) == Some("0"))
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn subcommands_inspect_induce_render_and_run() {
    let dir = std::env::temp_dir().join(format!("sem-synth-cli-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let input = dir.join("input.gds");
    fixture(&input);
    let config = dir.join("config.json");
    fs::write(
        &config,
        r#"{
        "top_cell":"TOP", "layer":10, "datatype":0,
        "origin_dbu":[-8,0], "grid":[3,2], "patch_px":32, "dbu_per_pixel":1,
        "defects":[{"operation":"remove", "rect_dbu":[50,10,55,15]}]
    }"#,
    )
    .unwrap();
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sem_synth"));
        command.current_dir(&dir);
        command
    };
    let ok = |args: &[&str]| {
        let result = cli().args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let info = ok(&["inspect", "input.gds"]);
    assert!(info.contains("Root cells: OTHER, TOP"));
    assert!(info.contains("10/0") && info.contains("11/0") && info.contains("nm/DBU"));
    assert!(ok(&["--help"]).contains("--remove"));

    let flags = [
        "--remove", "4", "12", "12", "18", "--add", "-5", "9", "0", "12",
    ];
    let mut induce = vec!["induce", "input.gds", "config.json", "edited.gds"];
    induce.extend(flags);
    ok(&induce);
    let edited = fs::read(dir.join("edited.gds")).unwrap();
    assert!(!cli().args(&induce).output().unwrap().status.success());
    assert_eq!(fs::read(dir.join("edited.gds")).unwrap(), edited);

    ok(&["render", "edited.gds", "config.json", "rendered"]);
    let mut run = vec!["run", "input.gds", "config.json", "combined"];
    run.extend(flags);
    ok(&run);
    assert_eq!(
        png(&dir.join("rendered/sem/0_0.png")),
        png(&dir.join("combined/sem/0_0.png"))
    );
    assert!(
        png(&dir.join("rendered/mask/0_0.png"))
            .iter()
            .all(|&value| value == 0)
    );
    assert_eq!(
        png(&dir.join("combined/mask/0_0.png"))
            .iter()
            .filter(|&&v| v == 255)
            .count(),
        63
    );
    let run_config: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("combined/config.json")).unwrap()).unwrap();
    assert_eq!(run_config["defects"].as_array().unwrap().len(), 2);

    assert!(
        !cli()
            .args([
                "induce",
                "input.gds",
                "config.json",
                "bad.gds",
                "--remove",
                "4",
                "12"
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!dir.join("bad.gds").exists());
    fs::remove_dir_all(dir).unwrap();
}

fn command_fixture(name: &str) -> (std::path::PathBuf, impl Fn(&[&str]) -> std::process::Output) {
    let dir = std::env::temp_dir().join(format!("sem-synth-{name}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fixture(&dir.join("input.gds"));
    fs::write(
        dir.join("config.json"),
        r#"{
        "top_cell":"TOP", "layer":10, "datatype":0,
        "origin_dbu":[0,0], "grid":[3,2], "patch_px":32, "dbu_per_pixel":1
    }"#,
    )
    .unwrap();
    let workdir = dir.clone();
    let run = move |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_sem_synth"))
            .current_dir(&workdir)
            .args(args)
            .output()
            .unwrap()
    };
    (dir, run)
}

fn succeeded(result: std::process::Output) {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn connection_commands_verify_the_selected_material_path() {
    let (dir, run) = command_fixture("connections");
    succeeded(run(&[
        "run",
        "input.gds",
        "config.json",
        "bridge",
        "--connect",
        "8",
        "16",
        "42",
        "16",
        "4",
    ]));
    assert_eq!(
        png(&dir.join("bridge/mask/0_0.png"))
            .iter()
            .filter(|&&v| v == 255)
            .count(),
        64
    );
    succeeded(run(&[
        "run",
        "bridge/defective.gds",
        "config.json",
        "open",
        "--disconnect",
        "8",
        "16",
        "42",
        "16",
        "20",
        "14",
        "24",
        "18",
    ]));
    assert_eq!(
        png(&dir.join("open/mask/0_0.png"))
            .iter()
            .filter(|&&v| v == 255)
            .count(),
        16
    );

    let rejected = run(&[
        "induce",
        "bridge/defective.gds",
        "config.json",
        "partial.gds",
        "--disconnect",
        "8",
        "16",
        "42",
        "16",
        "20",
        "14",
        "24",
        "16",
    ]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("still connected"));
    assert!(!dir.join("partial.gds").exists());

    let rejected = run(&[
        "induce",
        "bridge/defective.gds",
        "config.json",
        "linked.gds",
        "--connect",
        "8",
        "16",
        "42",
        "16",
        "6",
    ]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("already connected"));
    assert!(!dir.join("linked.gds").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn whole_field_and_prime_patch_count_have_identical_pixels() {
    let (dir, run) = command_fixture("images");
    for (mode, output) in [
        (&["--whole"][..], "whole"),
        (&["--patches", "5"][..], "five"),
    ] {
        let mut args = vec![
            "run",
            "input.gds",
            "config.json",
            output,
            "--remove",
            "4",
            "12",
            "12",
            "18",
        ];
        args.extend_from_slice(mode);
        succeeded(run(&args));
    }
    let (width, height, whole) = read_png(&dir.join("whole/sem/0_0.png"));
    assert_eq!((width, height), (96, 64));
    assert_eq!(
        fs::read_to_string(dir.join("whole/manifest.csv"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    let manifest = fs::read_to_string(dir.join("five/manifest.csv")).unwrap();
    assert_eq!(manifest.lines().count(), 6);
    let mut stitched = vec![None; width * height];
    for line in manifest.lines().skip(1) {
        let fields: Vec<_> = line.split(',').collect();
        let bounds: Vec<usize> = fields[2..6].iter().map(|v| v.parse().unwrap()).collect();
        let (tile_width, tile_height, pixels) = read_png(&dir.join("five").join(fields[8]));
        assert_eq!(
            (tile_width, tile_height),
            (bounds[2] - bounds[0], bounds[3] - bounds[1])
        );
        for (j, line) in pixels.chunks_exact(tile_width).enumerate() {
            let start = (height - bounds[3] + j) * width + bounds[0];
            for (slot, &value) in stitched[start..start + tile_width].iter_mut().zip(line) {
                assert!(slot.replace(value).is_none(), "overlapping tiles");
            }
        }
    }
    assert_eq!(
        stitched.into_iter().collect::<Option<Vec<_>>>().unwrap(),
        whole
    );
    assert!(
        !run(&[
            "render",
            "input.gds",
            "config.json",
            "invalid",
            "--patches",
            "0"
        ])
        .status
        .success()
    );
    assert!(!dir.join("invalid").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fit_uses_the_selected_layer_bounds_without_a_manual_roi() {
    let (dir, run) = command_fixture("fit");
    succeeded(run(&[
        "render",
        "input.gds",
        "config.json",
        "fitted",
        "--fit",
        "--whole",
    ]));
    let (width, height, _) = read_png(&dir.join("fitted/sem/0_0.png"));
    assert_eq!((width, height), (96, 32));
    let manifest = fs::read_to_string(dir.join("fitted/manifest.csv")).unwrap();
    let record = manifest
        .lines()
        .nth(1)
        .unwrap()
        .split(',')
        .collect::<Vec<_>>();
    assert_eq!(&record[2..6], ["0", "8", "96", "40"]);

    succeeded(run(&[
        "run",
        "input.gds",
        "config.json",
        "extended",
        "--fit",
        "--whole",
        "--add",
        "96",
        "10",
        "100",
        "14",
    ]));
    assert_eq!(read_png(&dir.join("extended/sem/0_0.png")).0, 100);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn streamed_whole_image_preserves_pixels_across_the_render_block_boundary() {
    let (dir, run) = command_fixture("stream");
    let config = dir.join("config.json");
    fs::write(
        &config,
        r#"{
        "top_cell":"TOP", "layer":10, "datatype":0,
        "origin_dbu":[0,0], "grid":[33,1], "patch_px":32, "dbu_per_pixel":1
    }"#,
    )
    .unwrap();
    for (output, options) in [("whole", &["--whole"][..]), ("grid", &[][..])] {
        let mut args = vec![
            "run",
            "input.gds",
            "config.json",
            output,
            "--add",
            "1023",
            "6",
            "1027",
            "9",
        ];
        args.extend_from_slice(options);
        succeeded(run(&args));
    }
    for channel in ["sem", "clean", "mask"] {
        let (width, height, whole) = read_png(&dir.join(format!("whole/{channel}/0_0.png")));
        assert_eq!((width, height), (1056, 32));
        for col in [31, 32] {
            let tile = png(&dir.join(format!("grid/{channel}/{col}_0.png")));
            for row in 0..height {
                let start = row * width + col * 32;
                assert_eq!(&whole[start..start + 32], &tile[row * 32..(row + 1) * 32]);
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn interactive_session_keeps_a_plan_and_runs_commands_with_quoted_paths() {
    use std::io::Write;
    use std::process::Stdio;

    let (dir, _) = command_fixture("session");
    fs::rename(dir.join("input.gds"), dir.join("chip layout.gds")).unwrap();
    fs::rename(dir.join("config.json"), dir.join("chip config.json")).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_sem_synth"))
        .arg("interactive")
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"
/open "chip layout.gds"
/config "chip config.json"
/connect 8 16 42 16 4
/undo
/remove 6 8
/connect 8 16 42 16 4
/status
/whole
/fit on
/run "whole output"
/patches 5
/run "split output"
/quit
/run "after quit"
"#,
        )
        .unwrap();
    let result = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("chip layout.gds") && stdout.contains("1 pending edit"),
        "{stdout}"
    );
    assert!(
        stderr.contains("--remove requires 4 integer arguments"),
        "{stderr}"
    );
    let whole = dir.join("whole output");
    let split = dir.join("split output");
    assert_eq!(
        fs::read_to_string(whole.join("manifest.csv"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        fs::read_to_string(split.join("manifest.csv"))
            .unwrap()
            .lines()
            .count(),
        6
    );
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(split.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["defects"].as_array().unwrap().len(), 1);
    assert!(!dir.join("after quit").exists());
    fs::remove_dir_all(dir).unwrap();
}

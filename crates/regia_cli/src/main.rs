// SPDX-License-Identifier: MPL-2.0
//! The `regia` command: new, editor, run, cook, package, prepare, doctor.
//!
//! Specification: `docs/specs/21-tooling-and-packaging.md`. `regia package` builds Linux, Windows
//! and Android (APK / AAB, release signing) packages; `regia install-android` installs and
//! launches the Android build.
//!
//! [`dispatch`] is the whole command after its arguments: it prints through [`regia_cli::console`] and returns
//! the exit code (spec 21 § 11, ADR-16920), so the tests run every command in-process.

// `println!` and its siblings write to the current console.
#[macro_use]
extern crate regia_project_upgrade;

// Before `commands`: its `outln!`/`out!` macros print for the `--json` mode (ADR-7217).
#[macro_use]
mod json_out;
mod android;
mod cloth_train;
mod commands;
use regia_cli::manifest;
#[cfg(test)]
mod conventions_tests;
#[cfg(all(windows, test))]
mod owner_only;
mod process;

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

#[cfg(test)]
use regia_cli::console;
use regia_cli::exit_code;

use clap::{Args, CommandFactory, Parser, Subcommand};
use tracing_subscriber::EnvFilter;

/// Regia engine command-line tool.
#[derive(Debug, Parser)]
#[command(name = "regia", version = regia_core::engine_version::VERSION_TEXT, about)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
    /// Make no network update check in this run (ADR-16006); the same as `REGIA_NO_UPDATE_CHECK=1`.
    #[arg(long, global = true)]
    no_update_check: bool,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Call one protocol method and print its result (specs/21 § 1: `regia agent call <method> [json]`).
    Call(commands::agent::AgentCallArgs),
    /// Serve a browser game's development page behind this project's agent endpoint, through Chromium
    /// DevTools (`--cdp`) or WebDriver (`--webdriver`) (spec 141 § 10, ADR-11328).
    WebBridge(commands::agent::AgentWebBridgeArgs),
}

/// `regia agent`: `--stdio` is the MCP stdio server, otherwise a subcommand (`call`, `web-bridge`).
///
/// The flag is not a subcommand. Client configs pass args `["agent", "--stdio"]`, which clap
/// accepts here and rejects as `regia agent stdio`.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
struct AgentArgs {
    /// Serve the MCP stdio server (the same server as `regia mcp` without `--http` or `--headless`).
    #[arg(long)]
    stdio: bool,
    /// `call` or `web-bridge`.
    #[command(subcommand)]
    command: Option<AgentCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Configure the project.
    #[command(subcommand)]
    Project(commands::project::ProjectCommand),
    /// Talk to a running Regia Engine app through the agent protocol (specs/23).
    Agent(AgentArgs),
    /// Build a distributable package (Linux tar.gz, Windows zip, Android APK/AAB with release signing);
    /// `--server` builds the dedicated server (spec 76).
    Package(commands::package::PackageArgs),
    /// Print the variables (`REGIA_GIT_HASH`, `REGIA_BUILD_VERSION`, `REGIA_BUILD_PROFILE`, the Apple
    /// deployment target) and `--config` values `regia package` adds to the game's cargo build, for
    /// a game that builds with its own scripts (`--format kv|sh|ps1|github|json|args`).
    BuildEnv(commands::package::build_env::BuildEnvArgs),
    /// Copy the third-party runtime files `regia package` puts next to the executable (the DXC pair,
    /// the Steamworks redistributable, DLSS/XeSS runtimes) into `--out`, from the user's SDK folders.
    RuntimeFiles(commands::package::runtime_files::RuntimeFilesArgs),
    /// Package, install with adb, launch, and stream the app's logcat.
    InstallAndroid(commands::install_android::InstallAndroidArgs),
    /// Package (unless `--app`/`--no-build`), install and launch on the iOS Simulator or an iPhone
    /// or iPad, and stream the app's console (macOS only; spec 140 § 5.4).
    InstallIos(commands::install_ios::InstallIosArgs),
    /// Steam packaging and upload (specs/24 § 3): `--steam` with `regia package`,
    /// `regia steam upload`, `regia steam input-manifest` (the Steam Input actions file) and
    /// `regia steam layout` (the controller layout and its check).
    #[command(subcommand)]
    Steam(commands::steam::SteamCommand),
    /// Lockstep diagnosis: `regia net desync-replay <bundle>` replays a `*.desync.ron` bundle
    /// headless and names the first diverging tick and subsystem (spec 120 § 7.6);
    /// `regia net replay-audit <file>` checks a `.lsreplay` match replay bit for bit (ADR-8513).
    #[command(subcommand)]
    Net(commands::net::NetCommand),
    /// Run an MCP stdio server that attaches to a running Regia Engine app (specs/23 § 2).
    Mcp(commands::mcp::McpArgs),
    /// Cook project assets for the host platform (specs/12 § 6).
    Cook(commands::cook::CookArgs),
    /// Run content-format migrators (specs/12 § 4a).
    UpgradeProject(commands::upgrade_project::UpgradeProjectArgs),
    /// Preview a cooked asset in a window.
    Preview(commands::preview::PreviewArgs),
    /// Build and run the project's desktop launcher; `--dev` adds live asset reload (specs/12 § 8).
    Run(commands::run::RunArgs),
    /// Build and run the game's dedicated server from the dev cache, with `--clients N` headless
    /// clients and `--agent` the agent protocol server (spec 76 § 10).
    Server(commands::server::ServerArgs),
    /// One image of a running app's view: the real-time frame, or `--reference` traced by the
    /// reference path tracer (specs/27 § 5).
    // Boxed: its arguments are large (clippy `large_enum_variant`).
    Render(Box<commands::render::RenderArgs>),
    /// Bake a diffuse GI probe volume (`.fgiv`) with the reference path tracer: a built-in
    /// scene (`cornell`, `furnace`, `rolling-hills`) or a bake description (`.ron`). Boxed: its
    /// arguments are several times any other command's (clippy `large_enum_variant`).
    BakeGi(Box<commands::bake_gi::BakeGiArgs>),
    /// Run the public benchmark scene set headless and print frame stats; `--fetch` downloads it
    /// with checksums and licences (ADR-2089).
    Bench(commands::bench::BenchArgs),
    /// Remove regenerable project state: the cook and asset-db caches by default, `--cache` adds shader
    /// and pipeline caches, `--all` adds `build/`, `dist/` and `target/` (`--dry-run` lists first).
    Clean(commands::clean::CleanArgs),
    /// Check toolchains and print fixes.
    Doctor(commands::doctor::DoctorArgs),
    /// Plan and run the steps that install Regia Engine on this machine (spec 125 §§ 6.3, 10): `regia
    /// setup [--plan] [--json]`, `setup run [--steps a,b] [--yes] [--json]`, `setup status`, `setup
    /// answers set|get`, `setup connect`, `setup uninstall`. Exit 0 done, 1 a step failed, 2 usage,
    /// 3 a step needs the user.
    Setup(commands::setup::SetupArgs),
    /// Read and record the release licence (spec 125 § 8): `licence show [--summary] [--json]`,
    /// `licence status [--json]`, `licence accept` (terminal only, type `I accept`), `licence
    /// export-record --out FILE`. Exit 0 done, 1 not found, 3 needs the user.
    Licence(commands::licence::LicenceArgs),
    /// Warm shipped pipelines headless and write a stamp (stdout is JSON lines).
    Prepare(commands::prepare::PrepareArgs),
    /// Create a project from a template (`blank`, `first_person`, `third_person`, `top_down`, `quick`, `net-game`).
    New(commands::new_project::NewArgs),
    /// Bake a lightmap atlas (`.flmap`) for a scene's static meshes on the CPU: a built-in scene
    /// (`cornell`, `furnace`, `rolling-hills`) or a bake description (`.ron`); `--inspect` reads
    /// an existing `.flmap`.
    BakeLightmaps(commands::bake_lightmaps::BakeLightmapsArgs),
    /// Bake the mesh maps (normal, height, occlusion and more) of a batch manifest, high mesh onto
    /// low mesh, up to 8192 texels; `--report` writes the JSON report, `--json` prints it.
    BakeMeshMaps(commands::bake_mesh_maps::BakeMeshMapsArgs),
    /// What a built APK or AAB is made of: sizes per native ABI, paks, assets, dex, resources;
    /// `--json` for tools, `--budget-mb` to fail over a size.
    ApkSize(commands::apk_size::ApkSizeArgs),
    /// Data tables without the game's row type: `validate`, `to-csv`, `to-ron` (RFC 4180 CSV and
    /// `.table.ron`).
    #[command(subcommand)]
    Table(commands::table::TableCommand),
    /// Rule sets (`.rules.ron`, a match mode as data): `rules check <file>...` parses, checks and
    /// resolves each file and prints every error with its code and field path.
    #[command(subcommand)]
    Rules(commands::rules::RulesCommand),
    /// Crowd files: `crowd check <file>...` runs the engine's loaders over brains, motion trees, placements,
    /// archetypes and bakes, and prints every problem with its code and field path.
    #[command(subcommand)]
    Crowd(commands::crowd::CrowdCommand),
    /// Vehicle feel: `feel compare BEFORE.feelrec AFTER.feelrec --tol T.feeltol.ron` checks a run
    /// against a baseline (exit 1 when a metric moved); `feel record --scenario <name> --out FILE`
    /// runs a built-in feel scenario (ADR-14792).
    #[command(subcommand)]
    Feel(commands::feel::FeelCommand),
    /// Terrain tools: `terrain passages import <tunnels.json>` converts a partner game's `partner-tunnels/1` passage
    /// description to `<map>.passages.ron`; `terrain passages export` writes it back (spec 121 § 9.1);
    /// `terrain cook <map.meshlayers.ron>` cooks the canonical and render halves (spec 121 § 9.2);
    /// `terrain check-layers <map>` runs the spec 121 § 10 checks (`terrain.bake_report`).
    #[command(subcommand)]
    Terrain(commands::terrain::TerrainCommand),
    /// The DCC scene feed's reference client: stream a glTF file, record, replay, dump (specs/60 § 5.1).
    #[command(subcommand)]
    DccFeed(commands::dcc_feed::DccFeedCommand),
    /// Procedural graphs: `procgen graph check <file>` compiles a graph or variant and prints every error;
    /// `procgen import-scatter <file.scatter.ron> --out <dir>` writes a `.biome.ron`.
    #[command(subcommand)]
    Procgen(commands::procgen::ProcgenCommand),
    /// Query the cook's asset registry without loading assets: `assets query` by tag, type,
    /// path, dependencies or referencers; `assets tags` lists tag keys and values.
    #[command(subcommand)]
    Assets(commands::assets_query::AssetsCommand),
    /// Signed self-update manifests: `update keygen` makes a signing key, `update manifest` writes and signs a
    /// release's manifest, `update verify` checks one against the game's public keys. Without a subcommand,
    /// `update --from DIR [--verify-only]` checks a release's signed SHA256SUMS and swaps the engine's binaries,
    /// `update --rollback` puts the kept version back (ADR-15344).
    Update(commands::update_sign::UpdateArgs),
    /// Content chunks: cook a DLC or patch chunk against a frozen base (specs/40).
    #[command(subcommand)]
    Content(commands::content::ContentCommand),
    /// Localization workflow: `gather` keys into each locale, `validate` the locales, write a
    /// `pseudo` locale, print `plural` categories (exit 1 when a check fails).
    #[command(subcommand)]
    Loc(commands::loc::LocCommand),
    /// Unwrap and pack a `.obj` mesh into a lightmap UV atlas (charts, conformal flattening,
    /// bitmap packing; ADR-1483); `--out` writes the mesh with the atlas UVs, `--json` for tools.
    Atlas(commands::atlas::AtlasArgs),
    /// Video tools: `media encode <frames dir | file.y4m> [file.wav] -o out.webm` encodes AV1 and
    /// Opus in WebM with Regia's own encoder and checks the file with the cook's validator (ADR-3369).
    #[command(subcommand)]
    Media(commands::media_encode::MediaCommand),
    /// Import a Tiled tileset's (or map's) Wang sets and terrains as `.autotile.ron` rules, one
    /// file per tileset with usable terrains (ADR-2597).
    TiledAutotile(commands::tiled_autotile::TiledAutotileArgs),
    /// Inspect an `.fbx` (ADR-1602) or `.obj` file with its importer: nodes, meshes, skins, morph
    /// targets, materials and texture lookups, clips, unit and up axis; `--out` writes the
    /// converted `.glb` the cook would import, `--json` for tools.
    Import(commands::import::ImportArgs),
    /// Export a level, a prefab or some entities to a DCC tool: `export glb --level L | --prefab P
    /// [--entities GUIDS] --out FILE.glb` (nodes, meshes, PBR materials with PNG textures, lights,
    /// cameras; skins and clips with `--skins` and `--animations`).
    /// `export usda --glb FILE.glb --out FILE.usda` writes a USDA stage from that binary (ADR-4604).
    #[command(subcommand)]
    Export(commands::export::ExportCommand),
    /// Pre-fracture a closed mesh (`.glb`, or `--box X,Y,Z`) into Voronoi chunks and cook the
    /// destruction chunk asset: writes `<out>.fracture.ron` and `<out>.destructible.ron`.
    Fracture(commands::fracture::FractureArgs),
    /// Foliage dynamics: `foliage adopt <mesh>` auto-rigs a static plant mesh, picks the preset that
    /// matches its sway and writes `<stem>.plantdyn.ron` and `<stem>.plantdyn.bin`; `foliage
    /// auto-rig <mesh>` prints the skeleton it finds (spec 141, ADR-10995).
    #[command(subcommand)]
    Foliage(commands::foliage::FoliageCommand),
    /// The learned cloth model: `cloth train` trains it on generated bodies, garments and motions, and
    /// `cloth evaluate <model>` measures it on a garment the training never sees (spec 55 § 11.10).
    #[command(subcommand)]
    Cloth(cloth_train::ClothCommand),
    /// The project's extensions: `plugin list`, `info`, `check`, `enable`, `disable`, `sync`,
    /// `build`, `new` (specs/57). Extension code is trusted native code, not sandboxed.
    #[command(subcommand)]
    Plugin(commands::plugin::PluginCommand),
    /// Convert a level between the single file (`.level.ron`) and the directory form
    /// (`.level.d/`, one file per entity): `level split`, `level merge` (spec 37).
    #[command(subcommand)]
    Level(commands::level::LevelCommand),
    /// Trace files: `trace export` converts a `.regiatrace` recording to JSON lines or the
    /// public Trace Event Format.
    #[command(subcommand)]
    Trace(commands::trace::TraceCommand),
    /// Run the functional tests placed in a level (`regia test --level L`), launch a
    /// multi-process playthrough (`regia test session FILE`), or start N copies
    /// (`regia test fleet --copies N`). `REGIA_SESSION_RENDER=0` runs a `regia::run_with` game
    /// with no window, no surface and no GPU device (spec 41 § 2.8, ADR-16423). A `server`-feature
    /// build has no window either way. Exit 0 passed, 1 failed, 2
    /// aborted or undecided, 3 no tests ran, 4 harness or launch failure (specs/41).
    Test(commands::test::TestArgs),
    /// Engine releases and the version policy (spec 94): `engine info` (this engine, a project's
    /// requirement and pin), `engine package` (a release directory with a file manifest), `engine
    /// verify` (check a release copy), `engine chunk` (release chunks under a byte cap, ADR-8404);
    /// `--json` for tools.
    #[command(subcommand)]
    Engine(commands::engine::EngineCommand),
    /// Run the editor on a project; `--headless` runs it without a window for CI and cloud agents
    /// (one `{"event":"ready"}` JSON line on stdout when the agent server listens; specs/21 § 1).
    Editor(commands::editor::EditorArgs),
    /// Generators (`generators/<name>.toml`, specs/23 § 6): `gen list`, `gen run <name>` (outputs
    /// with provenance generator + seed), `gen verify` (exit 1 with a diff list when a byte differs).
    #[command(subcommand)]
    Gen(commands::r#gen::GenCommand),
    /// Product viewer packages (ADR-2540): `viewer pack <kit> <recipe> -o <dir>` cooks one with a
    /// size report, `viewer verify <dir>` checks its hashes, `viewer standin -o <dir>` writes the
    /// generic stand-in kit and recipes.
    #[command(subcommand)]
    Viewer(commands::viewer::ViewerCommand),
    /// Write the project map (`project-map.md` and `project-map.json`): kinds, prefabs, components,
    /// the systems that read and write them (`--live`), levels and a where-to-look index (spec 101).
    Describe(commands::describe::DescribeArgs),
    /// Project-side checks before a merge or a cook: the kind lint at `[kinds] strictness`; exit 1 on
    /// an error finding (spec 101 § 5).
    Preflight(commands::describe::PreflightArgs),
    /// Golden proposals agents made with `agent.bless_golden`: `golden list`, `golden accept <id>`
    /// (a person at a terminal, typing the golden's name), `golden reject <id>` (ADR-2821).
    #[command(subcommand)]
    Golden(commands::golden::GoldenCommand),
    /// Bake the open level's local reflection captures in the running app and save them to a
    /// `.fcap` named in the level; `--check FILE` reads a `.fcap` offline (ADR-2860).
    BakeCaptures(commands::bake_captures::BakeCapturesArgs),
    /// The git pre-commit hook that runs `assets validate --staged`: `hooks install` (`--force`
    /// replaces another hook and keeps it), `hooks uninstall`, `hooks status` (ADR-7789).
    #[command(subcommand)]
    Hooks(commands::hooks::HooksCommand),
    /// Replay a key track, check that it parses, or install a package and drive physical keys
    /// (ADR-8403, ADR-8452).
    /// `play-gate replay TRACK [--log FILE] [--require-clean-log] [--json]`,
    /// `play-gate check TRACK [--json]`,
    /// `play-gate physical PLAYER TRACK --out DIR [--until REGEX] [--walkto X Z]`,
    /// `play-gate run ARCHIVE TRACK --fresh-home --out DIR [--keymap FILE] [--within-frames N] [--json]`.
    #[command(subcommand)]
    PlayGate(commands::play_gate::PlayGateCommand),
    /// Stitch split tester uploads and summarize sessions, event rates and storms (ADR-8035).
    #[command(subcommand)]
    Logs(commands::logs::LogsCommand),
    /// Build a labeled JPEG contact sheet and a luma CSV.
    #[command(after_help = "\
Examples:
    regia contact-sheet --frames a.png b.png --out sheet.jpg
    regia contact-sheet --dirs frames/ --out sheet.jpg
    regia contact-sheet --pairs before/ after/ --out sheet.jpg

Exit codes:
    0  wrote the JPEG and the CSV beside it
    2  usage, a missing file, or an unsupported image (contact_sheet_usage, contact_sheet_io, contact_sheet_format)
")]
    ContactSheet(commands::contact_sheet::ContactSheetArgs),
    /// Verify, diff, or plan the upload of a release directory (ADR-8557).
    #[command(subcommand)]
    Release(commands::release::ReleaseCommand),
    /// Inspect, check, or rewrite one multiplayer match save (spec 123, ADR-10372).
    #[command(subcommand)]
    Match(commands::match_save::MatchCommand),
    /// Hash a voxel field file, or replay an op log on it (spec 122, ADR-16833).
    #[command(subcommand)]
    Voxel(commands::voxel::VoxelCommand),
    /// Bake a streamed level navigation mesh, or check it against the cooked cache.
    #[command(subcommand)]
    Nav(commands::nav::NavCommand),
    /// Compose an animation clip from the motion database: `anim synth` (ADR-10991).
    #[command(subcommand)]
    Anim(commands::anim::AnimCommand),
    /// Peer-log retention: `log status`, `log inspect`, `log prune-preview` and `log prune`
    /// (ADR-8552).
    #[command(subcommand)]
    Log(commands::log_retention::LogCommand),
    /// Check input binding files: `input lint` and `input diff` (ADR-14449).
    #[command(subcommand)]
    Input(commands::input_lint::InputCommand),
    /// Measure audio files: `audio levels` (ADR-14449).
    #[command(subcommand)]
    Audio(commands::audio_levels::AudioCommand),
    /// Run published tutorials again against an installed release and name each outdated step (ADR-16989).
    Walkthrough(commands::walkthrough::WalkthroughArgs),
    /// Print the completion script of a shell on stdout: `completions bash`, `zsh`, `fish`,
    /// `powershell` or `elvish` (ADR-16920).
    Completions(commands::completions::CompletionsArgs),
}

fn main() -> ExitCode {
    // Through `brand::env_var`, so the variable's name from before the rename still works, and
    // `brand::current_log_filter`, so directives naming the old crate names still match (ADR-1388,
    // ADR-1421, ADR-1429).
    let filter = regia_core::brand::env_var(regia_core::log::FILTER_ENV)
        .ok()
        .and_then(|text| EnvFilter::try_new(regia_core::brand::current_log_filter(&text)).ok())
        .unwrap_or_else(|| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    // A panic report goes to the settings folder's `logs` (ADR-16006), never the working directory.
    regia::platform::crash::install_panic_hook();
    dispatch(&std::env::args_os().collect::<Vec<_>>())
}

/// [`dispatch`] with what the command prints written to `out` and `err`. `args` starts with the
/// program's name.
#[cfg(test)]
fn run<A: Into<OsString>>(
    args: impl IntoIterator<Item = A>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> ExitCode {
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    console::capture(out, err, || dispatch(&args)).expect("the test's writers take the text")
}

/// The command line `regia` accepts: the derived one plus `export usda`, which is attached here, not
/// on `ExportCommand`, so `commands/export.rs` can change beside this file (ADR-4604).
fn command_line() -> clap::Command {
    let mut command = Cli::command();
    commands::export_usda::attach(&mut command);
    command
}

/// Runs the command line `args`, whose first item is the program's name, and returns its exit code.
fn dispatch(args: &[OsString]) -> ExitCode {
    let words: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let starts = |first: &str, second: &str| {
        args.get(1).is_some_and(|word| word == OsStr::new(first))
            && args.get(2).is_some_and(|word| word == OsStr::new(second))
    };
    // `package` is a flat command that requires `--platform`. `package parity`
    // is intercepted here so that flag is not demanded (ADR-8428).
    if starts("package", "parity") {
        return commands::package_parity::run(&words[3..]);
    }
    // Help for every command, including `export`, comes from this command. Anything other than
    // `export usda` is parsed again by the derived parser.
    let matches = match command_line().try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(err) => {
            if err.kind() == clap::error::ErrorKind::MissingRequiredArgument && starts("gen", "run") {
                eprintln!("error: gen_run_missing_name: provide a generator name or --all");
            }
            return commands::usage_error(&err);
        }
    };
    if let Some(code) = commands::export_usda::try_run(&matches) {
        return code;
    }
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => return commands::usage_error(&err),
    };
    if cli.no_update_check {
        regia_core::update_check::disable();
    }
    // `prepare` returns 0 (ready), 2 (`--check` and a prepare is still needed) or 1.
    if let CliCommand::Prepare(args) = &cli.command {
        return commands::prepare::run(args);
    }
    // `release` returns 0, 1 (verify found problems) or 2 (an input could not be read).
    if let CliCommand::Release(command) = &cli.command {
        return commands::release::run(command);
    }
    // `input` and `audio` return 0 (clean), 1 (findings) or 2 (usage or an unreadable file).
    if let CliCommand::Input(command) = &cli.command {
        return commands::input_lint::run(command);
    }
    if let CliCommand::Audio(command) = &cli.command {
        return commands::audio_levels::run(command);
    }
    // `walkthrough` returns 0 (all pass), 1 (broken), 2 (usage) or 3 (a picture changed).
    if let CliCommand::Walkthrough(args) = &cli.command {
        return commands::walkthrough::run(args);
    }
    // `bake-gi --from-scene --check` returns 0 (current), 2 (stale) or 1.
    if let CliCommand::BakeGi(args) = &cli.command
        && args.from_scene.check
    {
        return commands::bake_gi::from_scene::check(args);
    }
    // `render --camera`, `render --request` and `render --serve` return the same statuses (ADR-16819).
    if let CliCommand::Render(args) = &cli.command
        && args.scene_render.is_asked()
    {
        return commands::render_scene::run(args);
    }
    // `render --job`, `render --queue` and `render --sequence` return 0 (done), 2 (refused),
    // 3 (failed), 4 (cancelled) or 1 (ADR-1616, ADR-14896).
    if let CliCommand::Render(args) = &cli.command
        && (args.job.is_some() || args.queue.is_some() || args.sequence.is_some())
    {
        if args.queue.is_some() || args.sequence.is_some() {
            return commands::render::run_headless_batch(args);
        }
        return commands::render::run_job(args);
    }
    // `net desync-replay` returns 0 (replayed) or 1 (refused or failed; ADR-8455); `net replay-audit`
    // returns 0 (bit-exact) or 1 (a hash differs, or the file was refused; ADR-8513).
    if let CliCommand::Net(command) = &cli.command {
        return commands::net::run(command);
    }
    // `setup` returns 0 (done), 1 (a step failed), 2 (usage) or 3 (needs the user; ADR-10187).
    if let CliCommand::Setup(args) = &cli.command {
        return commands::setup::run(args);
    }
    // `licence` returns 0 (done), 1 (not found / parse), 3 (needs a terminal; ADR-10330).
    if let CliCommand::Licence(args) = &cli.command {
        return commands::licence::run(args);
    }
    // `bench` returns 0 (done), 2 (refused) or 1 (ADR-2089).
    if let CliCommand::Bench(args) = &cli.command {
        return commands::bench::run(args);
    }
    // `test` returns 0 (passed), 1 (failed), 2 (aborted or undecided), 3 (no tests) or 4 (harness failure).
    if let CliCommand::Test(args) = &cli.command {
        return commands::test::run(args);
    }
    // `terrain overview-bake` returns 2 on a bad map (ADR-8333). Other terrain errors stay 1.
    if let CliCommand::Terrain(command) = &cli.command {
        return commands::terrain::run_exit(command);
    }
    // `contact-sheet` returns 0 (wrote the files) or 2 (usage, missing file, or bad image).
    if let CliCommand::ContactSheet(args) = &cli.command {
        return commands::contact_sheet::run(args);
    }
    // `package`, `run` and a plain `cook` with `--json` end with one compact object on stdout
    // (spec 21 § 1, ADR-7217); everything else they print goes to stderr.
    if let Some(code) = run_json_command(&cli.command) {
        return code;
    }
    // `install-ios --json` prints its result line when the app runs, before the console streams.
    if let CliCommand::InstallIos(args) = &cli.command
        && args.json
    {
        return if commands::install_ios::run_json(args) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    // `mcp` and `agent --stdio` need an async runtime. `--stdio` does not pass `--headless`,
    // so it does not open an editor window. Everything else is sync.
    let agent_stdio = matches!(&cli.command, CliCommand::Agent(args) if args.stdio);
    if matches!(&cli.command, CliCommand::Mcp(_)) || agent_stdio {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        return match rt.block_on(async {
            match &cli.command {
                CliCommand::Mcp(args) => commands::mcp::run(args).await,
                CliCommand::Agent(args) if args.stdio => {
                    let mcp = commands::mcp::stdio_alias_args();
                    commands::mcp::run(&mcp).await
                }
                _ => unreachable!(),
            }
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let result = match &cli.command {
        CliCommand::Logs(command) => return commands::logs::run(command),
        CliCommand::Agent(args) => match &args.command {
            Some(AgentCommand::Call(call)) => commands::agent::call(call).map(drop),
            Some(AgentCommand::WebBridge(bridge)) => commands::agent::web_bridge(bridge),
            None => Err(anyhow::anyhow!(
                "`regia agent` needs `--stdio` or a subcommand (`call`, `web-bridge`)"
            )),
        },
        CliCommand::Package(args) => commands::package::run(args).map(drop),
        CliCommand::BuildEnv(args) => commands::package::build_env::run(args),
        CliCommand::RuntimeFiles(args) => commands::package::runtime_files::run(args),
        CliCommand::InstallAndroid(args) => commands::install_android::run(args),
        CliCommand::InstallIos(args) => commands::install_ios::run(args),
        CliCommand::Steam(commands::steam::SteamCommand::Upload(args)) => {
            // Credentials live in the environment only (specs/24 § 3): never in Regia.toml,
            // never on disk, never in logs. A dry run sends nothing and needs none (ADR-11314).
            // An illegal `--retries` is refused before that read.
            commands::steam::check_retry_bound(args.retries).and_then(|_| {
                let credentials = if args.dry_run {
                    Ok(commands::steam::SteamCredentials::from_env_or_unset())
                } else {
                    commands::steam::SteamCredentials::from_env()
                };
                credentials.and_then(|credentials| commands::steam::upload(args, &credentials).map(drop))
            })
        }
        CliCommand::Steam(commands::steam::SteamCommand::InputManifest(args)) => {
            commands::steam::input_manifest(args).map(|out| {
                if let Some(out) = out {
                    println!("steam input manifest: {}", out.display());
                }
            })
        }
        CliCommand::Steam(commands::steam::SteamCommand::Layout(args)) => commands::steam::layout(args),
        CliCommand::Cook(args) => commands::cook::run(args).map(drop),
        CliCommand::Project(args) => commands::project::run(args),
        CliCommand::UpgradeProject(args) => commands::upgrade_project::run(args).map(drop),
        CliCommand::Preview(args) => commands::preview::run(args).map(drop),
        CliCommand::Run(args) => commands::run::run(args),
        CliCommand::Server(args) => commands::server::run(args),
        CliCommand::Render(args) => commands::render::run(args),
        CliCommand::BakeGi(args) => commands::bake_gi::run(args),
        CliCommand::Doctor(args) => commands::doctor::run(args).map(drop),
        CliCommand::Clean(args) => commands::clean::run(args),
        CliCommand::New(args) => commands::new_project::run(args).map(drop),
        CliCommand::BakeLightmaps(args) => commands::bake_lightmaps::run(args),
        CliCommand::BakeMeshMaps(args) => commands::bake_mesh_maps::run(args),
        CliCommand::ApkSize(args) => commands::apk_size::run(args),
        CliCommand::Table(command) => commands::table::run(command),
        CliCommand::Rules(command) => commands::rules::run(command),
        CliCommand::Crowd(command) => commands::crowd::run(command),
        CliCommand::Feel(command) => commands::feel::run(command),
        CliCommand::Terrain(_) => unreachable!(),
        CliCommand::DccFeed(command) => commands::dcc_feed::run(command),
        CliCommand::Procgen(command) => commands::procgen::run(command),
        CliCommand::Viewer(command) => commands::viewer::run(command),
        CliCommand::Assets(command) => commands::assets_query::run(command),
        CliCommand::Update(command) => commands::update_sign::run(command),
        CliCommand::Content(command) => commands::content::run(command),
        CliCommand::Loc(command) => commands::loc::run(command).and_then(|ok| {
            if ok {
                Ok(())
            } else {
                Err(anyhow::anyhow!("localization check failed"))
            }
        }),
        CliCommand::Atlas(args) => commands::atlas::run(args),
        CliCommand::Media(command) => commands::media_encode::run(command),
        CliCommand::TiledAutotile(args) => commands::tiled_autotile::run(args).map(drop),
        CliCommand::Import(args) => commands::import::run(args),
        CliCommand::Fracture(args) => commands::fracture::run(args),
        CliCommand::Foliage(command) => commands::foliage::run(command),
        CliCommand::Cloth(command) => cloth_train::run(command),
        CliCommand::Export(command) => commands::export::run(command),
        CliCommand::Plugin(command) => commands::plugin::run(command).and_then(|ok| {
            if ok {
                Ok(())
            } else {
                Err(anyhow::anyhow!("extension check failed"))
            }
        }),
        CliCommand::Level(command) => commands::level::run(command),
        CliCommand::Trace(command) => commands::trace::run(command),
        CliCommand::Engine(command) => commands::engine::run(command),
        CliCommand::Editor(args) => commands::editor::run(args),
        CliCommand::Gen(command) => commands::r#gen::run(command),
        CliCommand::Describe(args) => commands::describe::run_describe(args),
        CliCommand::Preflight(args) => commands::describe::run_preflight(args).and_then(|passed| {
            if passed {
                Ok(())
            } else {
                Err(anyhow::anyhow!("regia preflight: the kind lint found errors"))
            }
        }),
        CliCommand::Golden(command) => commands::golden::run(command),
        CliCommand::BakeCaptures(args) => commands::bake_captures::run(args),
        CliCommand::Hooks(command) => commands::hooks::run(command),
        CliCommand::PlayGate(command) => commands::play_gate::run(command),
        CliCommand::Release(_) => unreachable!(),
        CliCommand::Nav(command) => commands::nav::run(command),
        CliCommand::Anim(command) => commands::anim::run(command),
        CliCommand::Log(command) => commands::log_retention::run(command),
        CliCommand::Prepare(_) => unreachable!(),
        CliCommand::Bench(_) => unreachable!(),
        CliCommand::Setup(_) => unreachable!(),
        CliCommand::Licence(_) => unreachable!(),
        CliCommand::Net(_) => unreachable!(),
        CliCommand::Mcp(_) => unreachable!(),
        CliCommand::Test(_) => unreachable!(),
        CliCommand::ContactSheet(_) => unreachable!(),
        CliCommand::Match(command) => commands::match_save::run(command),
        CliCommand::Voxel(command) => commands::voxel::run(command),
        CliCommand::Input(_) => unreachable!(),
        CliCommand::Audio(_) => unreachable!(),
        CliCommand::Walkthrough(_) => unreachable!(),
        CliCommand::Completions(args) => commands::completions::run(args, command_line()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            // Stable exit code of a usage error and of an unsupported server platform (spec 76 § 3).
            if err.is::<commands::assets_validate::UsageError>()
                || err.is::<commands::package::ServerPlatformUnsupported>()
                || err.is::<commands::play_gate::PlayGateUsage>()
            {
                ExitCode::from(exit_code::USAGE)
            } else if err.is::<commands::doctor::DoctorIncomplete>() {
                ExitCode::from(commands::doctor::DoctorIncomplete::EXIT_CODE)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// Runs `regia package --json`, `regia run --json`, a plain `regia cook --json`, `regia build-env
/// --json` and `regia runtime-files --json` in the one-object mode ([`json_out`]); `None` for every
/// other command. A failure prints `ok: false` with an `error` code (`package_failed`, `run_failed`,
/// `cook_failed`, `build_env_failed`, `runtime_files_failed` or a documented specific code, or
/// `server_platform_unsupported` with exit code 2) after the usual `error:` line on stderr.
fn run_json_command(command: &CliCommand) -> Option<ExitCode> {
    let (outcome, code) = match command {
        CliCommand::Package(args) if args.json => {
            json_out::set(true);
            let outcome = if args.audit_dir.is_some() {
                commands::package::audit_existing(args).map(Some)
            } else if args.audit_artifact.is_some() {
                commands::package::audit_artifact_only(args).map(Some)
            } else {
                commands::package::run(args)
                    .map(|artifact| Some(commands::package::json_result(args, &artifact)))
            };
            (outcome, "package_failed")
        }
        CliCommand::Run(args) if args.json => {
            json_out::set(true);
            (commands::run::run_json(args).map(Some), "run_failed")
        }
        CliCommand::BuildEnv(args) if args.json => {
            json_out::set(true);
            (
                commands::package::build_env::run_json(args).map(Some),
                "build_env_failed",
            )
        }
        CliCommand::RuntimeFiles(args) if args.json => {
            json_out::set(true);
            (
                commands::package::runtime_files::stage(args).map(Some),
                "runtime_files_failed",
            )
        }
        CliCommand::Cook(args) if args.plain_json() => {
            json_out::set(true);
            // The cook prints its own object on success.
            (commands::cook::run(args).map(|()| None), "cook_failed")
        }
        _ => return None,
    };
    Some(match outcome {
        Ok(value) => {
            let ok = value.as_ref().is_none_or(|v| v["ok"] == true);
            if let Some(value) = value {
                json_out::emit(&value);
            }
            if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Err(err) => {
            eprintln!("error: {err:#}");
            let server = err.is::<commands::package::ServerPlatformUnsupported>();
            let code = if server {
                "server_platform_unsupported"
            } else if let Some(container) = err.downcast_ref::<commands::package_container::ContainerError>()
            {
                // `regia package --container`'s stable codes (ADR-8835).
                container.code
            } else if let Some(sign) = err.downcast_ref::<regia_cli::windows_sign::SignError>() {
                // `regia package --sign`'s stable codes (ADR-10416).
                sign.code
            } else {
                code
            };
            // `build-env` and `runtime-files` name their documented code at the start of the message.
            let code = if matches!(command, CliCommand::BuildEnv(_) | CliCommand::RuntimeFiles(_)) {
                commands::package::runtime_files::error_code(&err, code)
            } else {
                code.to_string()
            };
            let code = code.as_str();
            if let Some(stop) = err.downcast_ref::<commands::assets_validate::LintStop>() {
                json_out::emit(&serde_json::json!({
                    "ok": false,
                    "error": {"code": stop.code, "message": stop.message},
                    "lint": {"status": stop.status, "report": stop.report},
                }));
            } else if let Some(hygiene) = err.downcast_ref::<regia_cli::package_hygiene::AuditError>() {
                json_out::emit(&serde_json::json!({
                    "ok": false,
                    "error": {
                        "code": hygiene.code,
                        "message": hygiene.location,
                        "location_id": hygiene.location_id,
                        "matcher_bytes": hygiene.matcher_bytes,
                        "matchers_compiled": hygiene.matchers_compiled,
                    },
                    "hygiene": hygiene.report,
                }));
            } else {
                json_out::emit(&json_out::failure(code, &err));
            }
            if server {
                ExitCode::from(exit_code::USAGE)
            } else {
                ExitCode::FAILURE
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    /// `regia agent --stdio` is a flag of `agent`, not a subcommand, and it does not start an editor.
    #[test]
    fn agent_stdio_is_a_flag_alias() {
        let cli = Cli::try_parse_from(["regia", "agent", "--stdio"]).expect("stdio");
        let CliCommand::Agent(args) = cli.command else {
            panic!("expected agent");
        };
        assert!(args.stdio);
        assert!(args.command.is_none());
        let alias = commands::mcp::stdio_alias_args();
        assert!(!alias.headless);
        assert!(alias.http.is_none());
        assert!(!alias.attach);
        assert_eq!(alias.project, std::path::PathBuf::from("."));

        let cli = Cli::try_parse_from(["regia", "agent", "call", "agent.hello"]).expect("call");
        let CliCommand::Agent(args) = cli.command else {
            panic!("expected agent call");
        };
        assert!(!args.stdio);
        assert!(matches!(args.command, Some(AgentCommand::Call(_))));
    }

    #[test]
    fn subcommands_parse() {
        assert!(
            Cli::try_parse_from(["regia", "package", "--platform", "android", "--format", "apk"]).is_ok()
        );
        assert!(Cli::try_parse_from(["regia", "install-android", "--device", "X", "--no-logcat"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "install-ios", "--sim", "--no-console", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "regia",
                "package",
                "--platform",
                "ios",
                "--device",
                "--format",
                "ipa"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["regia", "agent", "call", "agent.hello"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "bench", "synthetic_cubes", "--size", "64x36", "--json"]).is_ok()
        );
        assert!(Cli::try_parse_from(["regia", "bench", "--size", "0x36"]).is_err());
        assert!(
            Cli::try_parse_from([
                "regia",
                "render",
                "--job",
                "cine/trailer.render_job.ron",
                "--date",
                "2026-10-28",
                "--dry-run",
                "--job-timeout-s",
                "60",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["regia", "agent", "agent.hello"]).is_err(),
            "the spec form is `agent call`"
        );
        assert!(
            Cli::try_parse_from([
                "regia",
                "agent",
                "call",
                "scene.query_entities",
                r#"{"name":"Player"}"#,
                "--project",
                "/p"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["regia", "mcp"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "mcp", "--project", "/p", "--attach"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "doctor"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "regia",
                "trace",
                "export",
                "a.regiatrace",
                "--format",
                "trace-event"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["regia", "bake-gi", "cornell", "--rays", "64", "--out", "c.fgiv"]).is_ok()
        );
        assert!(
            Cli::try_parse_from(["regia", "bake-gi"]).is_err(),
            "a scene is required"
        );
        assert!(Cli::try_parse_from(["regia", "bake-gi", "--from-scene", "a.level.ron", "--check"]).is_ok());
        match Cli::try_parse_from(["regia", "bake-gi", "cornell", "--check-volume", "some.fgiv"])
            .expect("check-volume parses")
            .command
        {
            CliCommand::BakeGi(args) => {
                assert_eq!(
                    args.check_volume.as_deref(),
                    Some(std::path::Path::new("some.fgiv"))
                );
            }
            other => panic!("not bake-gi: {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["regia", "bake-gi", "cornell", "--check", "some.fgiv"]).is_err(),
            "--check takes no volume path"
        );
        assert!(
            Cli::try_parse_from(["regia", "preview", "a", "--out", "x.png"]).is_err(),
            "preview has no --out capture"
        );
        assert!(Cli::try_parse_from(["regia", "preview", "a", "--exit-after-frames", "1"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "regia",
                "bake-gi",
                "--from-scene",
                "a.level.ron",
                "--check",
                "--bake"
            ])
            .is_err(),
            "--check conflicts with --bake"
        );
        assert!(Cli::try_parse_from(["regia", "cook", "--stats"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "cook", "--project", "/p", "--stats"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "new", "My Game", "--template", "blank", "--path", "/tmp"]).is_ok()
        );
        // The name is asked on a terminal, so the parser takes the bare form; `new_project` refuses
        // it without a terminal (spec 143 § 3.6).
        assert!(Cli::try_parse_from(["regia", "new"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "doctor", "--platform", "android"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "package", "--platform", "linux", "--steam"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "package", "--server", "--platform", "windows"]).is_ok());
        // `run` refuses a macOS server with its stable code, so the parser takes the platform.
        assert!(Cli::try_parse_from(["regia", "package", "--server", "--platform", "macos"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "regia",
                "server",
                "--project",
                "/p",
                "--level",
                "a.level.ron",
                "--port",
                "7000",
                "--clients",
                "2",
                "--agent"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["regia", "server", "--clients", "x"]).is_err());
        let profile = |args: &[&str]| match Cli::try_parse_from(args).expect("parses").command {
            CliCommand::Package(args) => args.profile_name,
            _ => panic!("not package"),
        };
        assert_eq!(profile(&["regia", "package", "--platform", "linux"]), "dev");
        assert_eq!(
            profile(&["regia", "package", "--server", "--platform", "linux"]),
            "server",
            "--server defaults to the built-in server profile"
        );
        assert_eq!(
            profile(&[
                "regia",
                "package",
                "--server",
                "--platform",
                "linux",
                "--profile",
                "dev"
            ]),
            "dev"
        );
        assert!(Cli::try_parse_from(["regia", "steam", "upload", "--branch", "beta"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "steam", "upload", "--branch", "default", "--live"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "steam", "input-manifest", "--stdout"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "regia",
                "steam",
                "layout",
                "--family",
                "switch",
                "--allow-keyboard-only",
                "Console",
                "--allow-keyboard-only",
                "Screenshot",
                "--check",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["regia", "steam", "deploy", "--branch", "beta"]).is_err(),
            "the spec form is `steam upload`"
        );
        assert!(Cli::try_parse_from(["regia", "frobnicate"]).is_err());
        assert!(Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p", "--check"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p", "--status"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "regia",
                "prepare",
                "--cache-dir",
                "/tmp/p",
                "--force",
                "--threads",
                "2",
                "--no-nice",
                "--profile",
                "DesktopHigh",
                "--timeout-secs",
                "30"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "regia",
                "prepare",
                "--cache-dir",
                "/tmp/p",
                "--profile",
                "desktop-high"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p", "--profile", "nope"]).is_err(),
            "an unknown profile is a parse error"
        );
        assert!(
            Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p", "--threads", "0"]).is_err(),
            "threads start at 1"
        );
        assert!(
            Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p", "--check", "--force"]).is_err(),
            "--check does not warm"
        );
        assert!(
            Cli::try_parse_from(["regia", "prepare", "--cache-dir", "/tmp/p", "--status", "--check"])
                .is_err()
        );
    }

    #[test]
    fn editor_and_gen_subcommands_parse() {
        assert!(Cli::try_parse_from(["regia", "editor"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "editor", "game", "--headless", "--no-gpu"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "editor", "--project", "game", "--headless"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "editor", "--no-gpu"]).is_err(),
            "--no-gpu needs --headless"
        );
        assert!(
            Cli::try_parse_from(["regia", "editor", "a", "--project", "b"]).is_err(),
            "one project"
        );
        assert!(Cli::try_parse_from(["regia", "agent", "--stdio"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "agent", "call", "agent.hello"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "agent", "--stdio", "call", "agent.hello"]).is_err(),
            "--stdio is not combined with a subcommand"
        );
        assert!(
            Cli::try_parse_from(["regia", "agent"]).is_err(),
            "agent needs a flag or a subcommand"
        );
        assert!(Cli::try_parse_from(["regia", "mcp", "--headless", "--no-gpu"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "mcp", "--headless", "--attach"]).is_err(),
            "--attach never starts an editor"
        );
        assert!(
            Cli::try_parse_from(["regia", "mcp", "--no-gpu"]).is_err(),
            "--no-gpu needs --headless"
        );
        assert!(
            Cli::try_parse_from(["regia", "mcp", "--editor-timeout", "5"]).is_err(),
            "--editor-timeout needs --headless"
        );
        assert!(Cli::try_parse_from(["regia", "golden", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "golden", "accept", "7"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "golden", "reject", "7", "--note", "no"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "golden", "accept", "7", "--yes"]).is_err(),
            "accepting a golden has no way to skip the question"
        );
        assert!(Cli::try_parse_from(["regia", "gen", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "gen", "run", "rocks", "ground"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "gen", "run", "--all"]).is_ok());
        assert!(
            Cli::try_parse_from(["regia", "gen", "run"]).is_err(),
            "a name or --all"
        );
        assert!(Cli::try_parse_from(["regia", "gen", "run", "rocks", "--all"]).is_err());
        assert!(Cli::try_parse_from(["regia", "gen", "verify"]).is_ok());
        assert!(Cli::try_parse_from(["regia", "gen", "verify", "rocks", "--json", "--project", "p"]).is_ok());
    }

    #[test]
    fn contact_sheet_help_lists_examples_and_exit_codes() {
        let mut command = Cli::command();
        let sub = command.find_subcommand_mut("contact-sheet").expect("subcommand");
        let mut long = Vec::new();
        sub.write_long_help(&mut long).expect("long help");
        let long = String::from_utf8(long).expect("utf-8");
        assert!(long.contains("Examples:"), "{long}");
        assert!(long.contains("Exit codes:"), "{long}");
        let mut short = Vec::new();
        sub.write_help(&mut short).expect("short help");
        let short = String::from_utf8(short).expect("utf-8");
        assert!(short.contains("Examples:"), "{short}");
        assert!(short.contains("Exit codes:"), "{short}");
    }

    /// KI-WD-018 (ADR-10476): `regia terrain cook` and `check-layers` take `--heightfield`, which
    /// replaces the flat `--ground-y` ground (the two conflict), and the height mapping flags need it.
    #[test]
    fn terrain_cook_takes_a_heightfield() {
        for cmd in ["cook", "check-layers"] {
            assert!(
                Cli::try_parse_from([
                    "regia",
                    "terrain",
                    cmd,
                    "m.meshlayers.ron",
                    "--heightfield",
                    "h.png"
                ])
                .is_ok(),
                "{cmd}"
            );
            assert!(
                Cli::try_parse_from([
                    "regia",
                    "terrain",
                    cmd,
                    "m.meshlayers.ron",
                    "--heightfield",
                    "h.png",
                    "--height-scale-m",
                    "1024",
                    "--height-offset-m",
                    "-100",
                    "--width-m",
                    "512",
                ])
                .is_ok(),
                "{cmd}"
            );
            assert!(
                Cli::try_parse_from([
                    "regia",
                    "terrain",
                    cmd,
                    "m.meshlayers.ron",
                    "--heightfield",
                    "h.png",
                    "--ground-y",
                    "3",
                ])
                .is_err(),
                "{cmd}: --heightfield replaces --ground-y"
            );
            assert!(
                Cli::try_parse_from([
                    "regia",
                    "terrain",
                    cmd,
                    "m.meshlayers.ron",
                    "--height-scale-m",
                    "1024"
                ])
                .is_err(),
                "{cmd}: the mapping needs a heightfield"
            );
        }
    }

    /// Build-profile texture tier CLI parsing: `regia cook --profile` and `regia package
    /// --texture-tier` accept valid arguments and refuse conflicting or malformed flags.
    #[test]
    fn kib_build_profile_tier_cli_flags_parse_profile_and_override() {
        assert!(
            Cli::try_parse_from(["regia", "cook", "--profile", "low"]).is_ok(),
            "regia cook must accept --profile"
        );
        assert!(
            Cli::try_parse_from(["regia", "cook", "--profile", "low", "--texture-tier", "HIGH=2048"]).is_ok(),
            "regia cook must accept --profile alongside --texture-tier override"
        );
        assert!(
            Cli::try_parse_from(["regia", "cook", "--profile", "low", "--stats"]).is_err(),
            "--profile conflicts with --stats"
        );
        assert!(
            Cli::try_parse_from([
                "regia",
                "package",
                "--platform",
                "linux",
                "--profile",
                "low",
                "--texture-tier",
                "HIGH=2048",
            ])
            .is_ok(),
            "regia package must accept --texture-tier override"
        );
        let bad = Cli::try_parse_from([
            "regia",
            "package",
            "--platform",
            "linux",
            "--profile",
            "low",
            "--texture-tier",
            "BADTIER",
        ])
        .expect_err("malformed --texture-tier must fail parsing");
        assert!(
            bad.to_string().contains("texture_tier_invalid"),
            "unexpected error: {bad}"
        );
    }
}

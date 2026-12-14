// SPDX-License-Identifier: MPL-2.0
//! Native launch Stop, package cancellation and unpublished-forward cleanup (ADR-11360).
//!
//! This executable also stands in for cargo/the packaging CLI. TCP readiness messages make
//! cancellation deterministic; EOF on both lifetime sockets proves that both processes ended.
//! No shell, GPU, device, fixed temp directory, sleep or wall-clock assertion is needed.

use std::io::{BufRead as _, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::launch::{LaunchState, LaunchTools, Launcher};
use serde_json::{Value, json};

const HANG_GUARD: Duration = Duration::from_secs(120);

struct Client {
    app: App,
    inbox: Sender<Inbound>,
}

impl Client {
    fn new(root: &Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_owned()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_owned()),
        });
        app.init_resource::<Launcher>();
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.permissions.insert("build".into());
        permissions.config.rate_limit_per_second = 10_000;
        app.insert_resource(permissions);
        Self { app, inbox }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("dispatcher inbox");
        self.app.update();
        let response = answer.try_recv().expect("dispatcher answered");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(result), _) => Ok(result),
            _ => panic!("empty dispatcher response"),
        }
    }
}

fn option(args: &[String], key: &str) -> PathBuf {
    PathBuf::from(&args[args.iter().position(|arg| arg == key).expect("fixture option") + 1])
}

fn lifetime(port: &str, role: &str) -> TcpStream {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).expect("readiness connection");
    writeln!(stream, "{role} {}", std::process::id()).expect("readiness message");
    stream
}

fn fixture(args: &[String]) {
    if args[0] == "--parity16-descendant" {
        let mut stream = lifetime(&args[1], "descendant");
        let mut byte = [0];
        // Only termination by the editor ends this lifetime. The parent retains its peer.
        let _ = stream.read_exact(&mut byte);
        panic!("descendant lifetime socket closed before cancellation");
    }
    if args[0] == "package" && option(args, "--platform") == Path::new("android") {
        let root = option(args, "--project");
        let artifact = root.join("fixture.apk");
        std::fs::write(&artifact, b"simulated APK").expect("fixture APK");
        println!("{}", json!({"ok":true,"artifact":artifact}));
        return;
    }
    let root = if args[0] == "build" {
        option(args, "--manifest-path")
            .parent()
            .expect("manifest parent")
            .to_path_buf()
    } else {
        assert_eq!(args[0], "package");
        let staging = option(args, "--out");
        std::fs::write(staging.join("partial-package"), b"unfinished").expect("partial package");
        option(args, "--project")
    };
    block_process_tree(&root);
}

fn block_process_tree(root: &Path) {
    let port = std::fs::read_to_string(root.join("callback")).expect("callback port");
    let _lifetime = lifetime(port.trim(), "parent");
    let mut descendant = Command::new(std::env::current_exe().expect("fixture executable"))
        .args(["--parity16-descendant", port.trim()])
        .spawn()
        .expect("descendant");
    let _ = descendant.wait();
    panic!("fixture survived its descendant");
}

fn adb_fixture(args: &[String]) {
    if args[0] == "devices" {
        println!("List of devices attached\nPARITY16 device product:fixture model:fixture transport_id:1");
        return;
    }
    assert_eq!(args[0], "-s");
    assert_eq!(args[1], "PARITY16");
    // This launch's explicit PATH carries its private fixture root. Every tool is an absolute
    // self-executable override; no process environment or real adb/device is changed.
    let path = std::env::var_os("PATH").expect("fixture PATH");
    let root = std::env::split_paths(&path).next().expect("fixture root");
    match args[2].as_str() {
        "install" => println!("Success"),
        "shell" => match args[3].as_str() {
            "getprop" => println!("arm64-v8a"),
            "cat" => println!("sl local_address rem_address st"),
            "pidof" => println!("12345"),
            "am" => {}
            other => panic!("unexpected fixture shell command: {other}"),
        },
        "forward" if args[3] == "--remove" => {
            assert_eq!(args[4], "tcp:41999");
            let next = root.join("forward-removed.next");
            std::fs::write(&next, b"41999").expect("removed forward");
            std::fs::rename(next, root.join("forward-removed")).expect("publish removal");
        }
        "forward" => println!("41999"),
        "logcat" => block_process_tree(&root),
        other => panic!("unexpected fixture adb command: {other}"),
    }
}

struct Ready {
    sockets: mpsc::Receiver<TcpStream>,
    worker: std::thread::JoinHandle<()>,
}

impl Ready {
    fn new(root: &Path) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("readiness listener");
        let port = listener.local_addr().expect("readiness address").port();
        let temp = root.join("callback.next");
        std::fs::write(&temp, port.to_string()).expect("callback file");
        std::fs::rename(temp, root.join("callback")).expect("publish callback");
        let (tx, sockets) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("fixture connection");
                stream.set_read_timeout(Some(HANG_GUARD)).expect("hang guard");
                let mut reader = std::io::BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).expect("fixture ready");
                println!("process_ready {}", line.trim());
                tx.send(reader.into_inner()).expect("readiness receiver");
            }
        });
        Self { sockets, worker }
    }

    fn wait(self) -> Vec<TcpStream> {
        let streams = (0..2)
            .map(|_| {
                self.sockets
                    .recv_timeout(HANG_GUARD)
                    .expect("both processes ready")
            })
            .collect();
        self.worker.join().expect("readiness worker");
        streams
    }
}

fn assert_ended(streams: Vec<TcpStream>) {
    for mut stream in streams {
        let mut byte = [0];
        match stream.read(&mut byte) {
            Ok(0) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("fixture process retained its lifetime socket: {other:?}"),
        }
    }
}

fn acceptance() {
    let root = regia_test_utils::unique_temp_dir("parity16-process-cancel");
    std::fs::create_dir_all(&root).expect("project");
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"Cancel\"\nid = \"dev.regia.cancel\"\nversion = \"0.1.0\"\n",
    )
    .expect("project manifest");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"cancel-launcher\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("cargo manifest");
    std::fs::create_dir_all(root.join("launcher")).expect("launcher directory");
    std::fs::copy(root.join("Cargo.toml"), root.join("launcher/Cargo.toml")).expect("launcher manifest");
    let executable = std::env::current_exe().expect("executable");
    let mut client = Client::new(&root);
    client.app.world_mut().resource_mut::<Launcher>().tools = LaunchTools {
        cargo: Some(executable.clone()),
        ..Default::default()
    };
    client
        .call(
            "editor.launch_profiles",
            json!({"op":"save", "profile": {
                "name":"Cancel", "target":"standalone", "build_profile":"dev", "cook":"skip",
                "package":false, "device":null, "start_level":null, "extra_arguments":[]
            }}),
        )
        .expect("save profile");
    let ready = Ready::new(&root);
    client
        .call("editor.launch", json!({"profile":"Cancel"}))
        .expect("launch");
    let streams = ready.wait();
    let stopped = client.call("editor.launch_stop", json!({})).expect("Stop");
    assert_eq!(stopped["stopped"], true);
    assert_ended(streams);
    println!("parity16_launch_stop_children_ended");

    client
        .app
        .insert_resource(regia_agent::cook_package::RegiaCliProgram(executable));
    // Exercise both cancellation surfaces against a real process tree and private staging.
    for method in ["editor.cancel_task", "editor.cancel_job"] {
        let ready = Ready::new(&root);
        let started = client
            .call(
                "editor.package_start",
                json!({"target":"windows", "profile":"dev", "confirm":true}),
            )
            .expect("package");
        let streams = ready.wait();
        let staging = PathBuf::from(started["staging"].as_str().expect("staging"));
        assert!(staging.join("partial-package").is_file());
        let id = if method == "editor.cancel_task" {
            json!("package")
        } else {
            started["job"].clone()
        };
        client.call(method, json!({"id":id})).expect("cancel package");
        let outcome = client
            .app
            .world()
            .resource::<regia_editor::package_job::CliJobs>()
            .package
            .as_ref()
            .expect("package job")
            .wait()
            .expect("package outcome");
        assert_eq!(outcome["code"], "package_cancelled", "{outcome}");
        assert!(!staging.exists(), "cancel removed private staging");
        assert!(
            !root.join("dist/windows/partial-package").exists(),
            "no partial publication"
        );
        assert_ended(streams);
        println!("parity16_package_children_and_staging_removed {method}");
    }
    drop(client);
    std::fs::remove_dir_all(root).expect("cleanup");
}

fn endpoint_publication_failure() {
    let root = regia_test_utils::unique_temp_dir("parity16-unpublished-forward");
    std::fs::create_dir_all(root.join(".regia")).expect("project state");
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"Transport\"\nid = \"dev.regia.transport\"\nversion = \"0.1.0\"\n",
    )
    .expect("project manifest");
    std::fs::write(root.join(".regia/launch"), b"blocks endpoint publication").expect("blocking file");
    let executable = std::env::current_exe().expect("executable");
    let mut client = Client::new(&root);
    let mut paths = vec![root.clone()];
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    client.app.world_mut().resource_mut::<Launcher>().tools = LaunchTools {
        cli: Some(executable.clone()),
        adb: Some(executable),
        path_env: Some(std::env::join_paths(paths).expect("fixture PATH")),
        ..Default::default()
    };
    let ready = Ready::new(&root);
    client
        .call("editor.launch", json!({"target":"android", "device":"PARITY16"}))
        .expect("simulated Android launch");
    let streams = ready.wait();
    assert!(
        client
            .app
            .world()
            .resource::<Launcher>()
            .wait_for(|status| status.state == LaunchState::Running, HANG_GUARD),
        "the simulated logcat launch reached Running"
    );
    let status = client.call("editor.launch_status", json!({})).expect("status");
    assert_eq!(status["state"], "running", "{status}");
    assert!(status["agent"].is_null(), "{status}");
    assert!(status["transport"].is_null(), "{status}");
    assert_eq!(
        std::fs::read(root.join("forward-removed")).expect("unpublished forward removed"),
        b"41999"
    );
    let sources = client.call("editor.remote_sources", json!({})).expect("sources");
    assert!(!sources.to_string().contains("\"device\""), "{sources}");
    client
        .call("editor.launch_stop", json!({}))
        .expect("Stop simulated app");
    assert_ended(streams);
    println!("parity16_unpublished_forward_removed_before_stop");
    drop(client);
    std::fs::remove_dir_all(root).expect("cleanup");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "devices" | "-s"))
    {
        adb_fixture(&args);
    } else if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "build" | "package" | "--parity16-descendant"))
    {
        fixture(&args);
    } else {
        acceptance();
        endpoint_publication_failure();
    }
}

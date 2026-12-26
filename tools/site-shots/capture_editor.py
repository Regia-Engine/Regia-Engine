#!/usr/bin/env python3
"""Capture the editor still for the website (slot `home-editor`).

Builds a small project from the content `site_scenes export` writes and a level in it through the
agent protocol (terrain, sea, stone wall, boulders, sun, camera), then opens the saved project in a
second run of the real editor on a private X display, docks the panels, runs the example agent in
the Agent panel, and saves the window plus `panels.json`, the pixel rectangle of every visible panel
as the editor reports it.

`--hold` leaves the editor running after the capture until the file `<work>/stop` appears, so
`regia agent call` can try cameras and settings against it (the call environment is printed).

Example (on a machine with an RTX-class GPU):
    capture_editor.py --bins target/release --content /tmp/coast --project /models/coastline \
        --work /tmp/editor-shot --out home-editor.png --scale 1
"""

from __future__ import annotations

import argparse
import json
import math
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "beauty-shots"))
from capture_agent_sample import (  # noqa: E402
    call_agent,
    resize_x11_windows,
    start_xvfb,
    terminate_child,
    wait_for_agent,
)

LEVEL = "assets/levels/coastline.level.ron"
AGENT_NAME = "Example agent"
REQUEST = "Settle the boulders around the wall on the ground."
WIDTH, HEIGHT = 1600, 900

# Light fair-weather cloud, and the grade: open exposure, a little more contrast and color.
SETTINGS = json.dumps(
    {
        "atmosphere": {"preset": "Earth", "cloud_coverage": 0.2, "cloud_type": 0.0},
        "look": {"exposure_bias_ev": 1.2, "contrast": 1.2, "saturation": 1.15},
    }
)

PROJECT_TOML = """[project]
name = "Coastline"
id = "com.example.coastline"
version = "0.1.0"
build_number = 1
engine = "0.9.2"
organization = "Example"

[agent]
seat = "drive"
"""


BRIEF = """# Coastline

A stone ruin on a headland above the sea. Keep the stonework at real-world scale and rest every
boulder on the ground.
"""

# `tools` lets this script start the example agent in the Agent panel of its own throwaway project.
AGENT_TOML = """read_only = false
permissions = ["read", "edit_scene", "assets", "play", "tools"]
"""


def look_rotation(eye: list[float], target: list[float]) -> list[float]:
    """Quaternion (x, y, z, w) turning -Z toward `target` with +Y up and no roll."""
    dx, dy, dz = (t - e for t, e in zip(target, eye))
    yaw = math.atan2(-dx, -dz)
    pitch = math.atan2(dy, math.hypot(dx, dz))
    sy, cy = math.sin(yaw / 2), math.cos(yaw / 2)
    sp, cp = math.sin(pitch / 2), math.cos(pitch / 2)
    return [cy * sp, sy * cp, -sy * sp, cy * cp]


def level_ron(args: argparse.Namespace) -> str:
    """The starting level: the sun and the still's camera."""
    az, el = math.radians(args.sun_azimuth), math.radians(args.sun_elevation)
    toward = (math.cos(el) * math.sin(az), math.sin(el), -math.cos(el) * math.cos(az))
    travel = ", ".join(f"{-v:.6f}" for v in toward)
    eye = ", ".join(f"{v:.4f}" for v in args.eye)
    turn = ", ".join(f"{v:.7f}" for v in look_rotation(args.eye, args.target))
    sun_color = ", ".join(str(v) for v in args.sun_color)
    return f"""(
    format_version: 1,
    entities: [
        (
            guid: "5c0a5700-0000-4000-8000-000000000001",
            name: "Sun",
            components: {{
                "regia_scene::transform::Transform": (
                    translation: (0.0, 60.0, 0.0),
                    rotation: (0.0, 0.0, 0.0, 1.0),
                    scale: (1.0, 1.0, 1.0),
                ),
                "regia_render::lights::DirectionalLight": (
                    direction: ({travel}),
                    color: ({sun_color}),
                    illuminance: {args.sun_lux:.1f},
                    cast_shadows: true,
                    static_shadow: false,
                ),
            }},
        ),
        (
            guid: "5c0a5700-0000-4000-8000-000000000002",
            name: "Shot camera",
            components: {{
                "regia_scene::transform::Transform": (
                    translation: ({eye}),
                    rotation: ({turn}),
                    scale: (1.0, 1.0, 1.0),
                ),
            }},
        ),
    ],
)
"""


def layout(known: list[str]) -> dict:
    """Outliner, viewport and content browser on the left; inspector over agent on the right.

    A panel missing from `known` would be added as a tab of the bottom group, so the caller passes
    every panel the editor has.
    """

    def tabs(*ids: str) -> dict:
        return {"Tabs": {"tabs": list(ids), "active": 0}}

    def split(axis: str, fraction: float, first: dict, second: dict) -> dict:
        return {"Split": {"axis": axis, "fraction": fraction, "first": first, "second": second}}

    work = split("Horizontal", 0.2, tabs("outliner"), tabs("viewport"))
    left = split("Vertical", 0.7, work, tabs("content"))
    right = split("Vertical", 0.46, tabs("inspector"), tabs("agent"))
    return {
        "format_version": 3,
        "root": split("Horizontal", 0.785, left, right),
        "known_panels": known,
        "floating": [],
        "instances": {"content": {"folder": "assets/meshes"}},
    }


def fresh_folder(folder: Path) -> None:
    """Empties `folder`, refusing one that an earlier run of this script did not make."""
    marker = folder / ".site-shots"
    if folder.exists():
        if not marker.is_file():
            raise SystemExit(f"{folder} exists and this script did not make it")
        shutil.rmtree(folder)
    folder.mkdir(parents=True)
    marker.write_text("made by tools/site-shots/capture_editor.py\n", encoding="utf-8")


def prepare(args: argparse.Namespace, scene: dict) -> None:
    """Writes the project folder from the exported content."""
    project = args.project
    fresh_folder(project)
    (project / "assets/levels").mkdir(parents=True)
    (project / "Regia.toml").write_text(PROJECT_TOML, encoding="utf-8")
    (project / "brief.md").write_text(BRIEF, encoding="utf-8")
    (project / ".regia").mkdir()
    (project / ".regia/agent.toml").write_text(AGENT_TOML, encoding="utf-8")
    (project / LEVEL).write_text(level_ron(args), encoding="utf-8")
    shutil.copytree(args.content / "meshes", project / "assets/meshes")
    shutil.copytree(args.content / "layers", project / "assets/starter/terrain")
    (project / "assets/import").mkdir()
    shutil.copy2(args.content / scene["heightmap"]["file"], project / "assets/import")


def write_config(config: Path, args: argparse.Namespace) -> None:
    """Editor preferences (interface scale, the panel's agent) and the window size."""
    scale = args.scale
    config.mkdir(parents=True, exist_ok=True)
    command = [{"name": AGENT_NAME, "command": [str(args.bins / "examples/site_scenes"), "panel-agent"]}]
    text = json.dumps(json.dumps(command))
    (config / "editor_prefs.ron").write_text(
        "(format_version: 1, values: {"
        f'"appearance.ui_scale": Float({args.ui_scale * scale}), "agents.commands": Text({text})'
        "})\n",
        encoding="utf-8",
    )
    key = str(args.project)
    (config / "editor_window_state.ron").write_text(
        f'(format_version: 1, projects: {{"{key}": (monitor: None, position: Some((0, 0)), '
        f"size: ({WIDTH * scale}, {HEIGHT * scale}), fullscreen: false, maximized: false, "
        f'level: Some("{LEVEL}"), asset_tabs: [])}}, order: ["{key}"])\n',
        encoding="utf-8",
    )


class Editor:
    """Agent calls against the running editor."""

    def __init__(self, regia: Path, project: Path, agent_dir: Path) -> None:
        self.regia, self.project, self.agent_dir = regia, project, agent_dir

    def call(self, method: str, params: dict | None = None, out: Path | None = None, wait: float = 900.0) -> dict:
        """The call's result; raises with the editor's own message when it is refused."""
        done = call_agent(self.regia, self.project, self.agent_dir, method, params or {}, out, wait)
        if done.returncode != 0:
            raise RuntimeError(f"{method}: {done.stderr.strip() or done.stdout.strip()}")
        try:
            return json.loads(done.stdout)
        except json.JSONDecodeError:
            return {}

    def attempt(self, method: str, params: dict | None = None) -> dict:
        """Like `call`, but a refusal is printed and the capture goes on."""
        try:
            return self.call(method, params)
        except RuntimeError as error:
            print(f"warning: {error}", file=sys.stderr)
            return {}

    def find(self, name: str) -> int:
        """The entity named `name`."""
        for row in self.call("scene.query_entities", {"name": name})["entities"]:
            if row.get("name") == name:
                return row["entity"]
        raise RuntimeError(f"no entity named {name!r}")


def build_level(editor: Editor, scene: dict, args: argparse.Namespace) -> None:
    """Terrain, sea, stonework and look, all through the editor's own methods."""
    editor.call("editor.open_level", {"path": LEVEL, "discard": True})
    height = scene["heightmap"]
    made = editor.call(
        "editor.terrain_create",
        {
            "name": "coast",
            "layers": scene["layers"],
            "heightmap": f"assets/import/{height['file']}",
            "cell_size": height["cell_size"],
            "height_range": height["height_range"],
        },
    )
    print(json.dumps({k: made.get(k) for k in ("layers", "folder", "map_id", "world_width_m", "loaded")}))
    # The created stack has the layers' textures and default rules; the exported one has the
    # coast's rules (heights, slopes, tiling). The files keep the created stack's folder.
    shutil.copy2(args.content / "terrain.layers.ron", editor.project / made["layers"])
    # The edit viewport draws terrain without its textures and draws no water, so the ground around
    # the wall and the sea are meshes over the terrain.
    for surface in scene["surfaces"]:
        name = Path(surface["mesh"]).stem.replace("_", " ").capitalize()
        place(editor, name, surface)
    place(editor, "Stone wall", scene["wall"])
    for i, boulder in enumerate(scene["boulders"], start=1):
        raised = dict(boulder)
        x, y, z = boulder["translation"]
        raised["translation"] = [x, y + args.boulder_lift, z]
        place(editor, f"Boulder {i:02}", raised)
    editor.call("editor.world_settings_set", {"settings": json.loads(args.settings)})
    editor.call("editor.save_level", {})
    # The live cook of the replaced layer stack ends before the editor closes.
    time.sleep(10.0)


def place(editor: Editor, name: str, row: dict) -> None:
    """Spawns one entity that draws a mesh file; the level stores the file's path."""
    editor.call(
        "scene.spawn",
        {
            "name": name,
            "components": {
                "regia_scene::transform::Transform": {
                    "translation": row["translation"],
                    "rotation": row.get("rotation", [0.0, 0.0, 0.0, 1.0]),
                    "scale": row.get("scale", [1.0, 1.0, 1.0]),
                },
                "regia_render::runtime::MeshSource": {"mesh": f"assets/meshes/{row['mesh']}", "material": ""},
            },
        },
    )


def frame(editor: Editor, args: argparse.Namespace) -> None:
    """Camera, viewport display and the selected entity."""
    editor.call("editor.select", {"entities": [editor.find("Shot camera")]})
    editor.call("editor.camera_to_selection", {})
    editor.call(
        "editor.set_viewport",
        {
            "quality": args.quality,
            "fov": args.fov_deg,
            "grid": False,
            "origin": False,
            "icons": False,
            "bounds": False,
            "proxies": False,
            "stats": False,
            "info": False,
            "labels": False,
            "outline": False,
            "gizmo_hidden": args.hide_gizmo,
            "realtime": True,
            **({} if args.exposure_ev is None else {"exposure_ev": args.exposure_ev}),
        },
    )
    for group in ("transform", "snap", "camera", "view_show", "tools", "select"):
        editor.attempt(
            "editor.viewport_overlays",
            {"action": "set", "pane": "perspective", "group": group, "collapsed": True},
        )
    editor.call("editor.select", {"entities": [editor.find(args.select)]})


def run_agent(editor: Editor, args: argparse.Namespace) -> None:
    """One exchange in the Agent panel: a request, a plan, the approval, the result."""

    def session() -> dict:
        return editor.call("editor.agent_sessions", {})["sessions"][-1]

    def wait_for(text: str) -> None:
        deadline = time.monotonic() + 90
        while text not in json.dumps(session()):
            if time.monotonic() > deadline:
                raise RuntimeError(f"the example agent never said {text!r}")
            time.sleep(0.5)

    editor.call("editor.agent_sessions", {"action": "start", "command": AGENT_NAME, "mode": "act"})
    number = session()["id"]
    editor.call("editor.agent_sessions", {"action": "send", "session": number, "text": REQUEST})
    wait_for("Report how far")
    editor.call("editor.agent_sessions", {"action": "send", "session": number, "approve_plan": True})
    wait_for("Settled")
    # The outlines and labels around the agent's edits would cover the stones.
    editor.attempt("editor.agent_changes_highlight", {"scope": "off"})
    editor.call("editor.select", {"entities": [editor.find(args.select)]})
    editor.attempt("editor.inspector_reveal", {"type": "Transform", "path": "translation"})


def panel_rects(shown: dict, scale: int) -> dict:
    """Each visible panel's `x, y, w, h` in pixels of the 1600x900 image."""
    factor = shown["pixels_per_point"] / scale
    return {
        name: dict(zip("xywh", (round(v * factor) for v in rect)))
        for name, rect in sorted(shown["panel_regions"].items())
    }


def vector(raw: str) -> list[float]:
    """Three comma-separated numbers."""
    parts = [float(v) for v in raw.split(",")]
    if len(parts) != 3:
        raise argparse.ArgumentTypeError(f"expected x,y,z, got {raw!r}")
    return parts


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bins", type=Path, required=True, help="Cargo output folder with regia-editor, regia and examples/site_scenes")
    parser.add_argument("--content", type=Path, required=True, help="Folder `site_scenes export` wrote")
    parser.add_argument("--project", type=Path, required=True, help="Project folder to create (its path can show in the editor)")
    parser.add_argument("--work", type=Path, required=True, help="Scratch folder for config, logs and the agent endpoint")
    parser.add_argument("--out", type=Path, required=True, help="Output PNG; panels.json is written beside it")
    parser.add_argument("--scale", type=int, default=1, help="Interface and window scale: 1 is 1600x900, 2 is 3200x1800")
    parser.add_argument("--ui-scale", type=float, default=0.8, help="Interface scale at --scale 1")
    parser.add_argument("--eye", type=vector, default=[60.0, 16.8, 105.6], help="Camera position, metres")
    parser.add_argument("--target", type=vector, default=[43.6, 15.0, 80.0], help="Look-at point, metres")
    parser.add_argument("--fov-deg", type=float, default=50.0, help="Vertical field of view")
    parser.add_argument("--sun-azimuth", type=float, default=145.0, help="0 is out to sea, 90 is +X")
    parser.add_argument("--sun-elevation", type=float, default=30.0, help="Degrees above the horizon")
    parser.add_argument("--sun-lux", type=float, default=90000.0, help="Sun illuminance")
    parser.add_argument("--sun-color", type=vector, default=[1.0, 0.88, 0.72], help="Linear sun color")
    parser.add_argument("--settings", default=SETTINGS, help="LevelSettings fields as JSON")
    parser.add_argument("--boulder-lift", type=float, default=0.35, help="Metres the boulders hang above the ground before the agent settles them")
    parser.add_argument("--select", default="Stone wall", help="Entity shown in the inspector")
    parser.add_argument("--quality", default="desktop_ultra", help="Viewport quality preset")
    parser.add_argument("--exposure-ev", type=float, help="Fixed viewport exposure, EV100; automatic when left out")
    parser.add_argument("--hide-gizmo", action="store_true", help="Leave out the move handles on the selected entity")
    parser.add_argument("--settle-secs", type=float, default=45.0, help="Seconds for streaming and temporal passes to settle; over 30, or the marker of the agent's last edit still shows")
    parser.add_argument("--hold", action="store_true", help="Keep the editor running until <work>/stop exists")
    args = parser.parse_args()
    for name in ("bins", "content", "project", "work", "out"):
        setattr(args, name, getattr(args, name).resolve())

    scene = json.loads((args.content / "scene.json").read_text(encoding="utf-8"))
    prepare(args, scene)
    fresh_folder(args.work)
    agent_dir, home, config = args.work / "agent", args.work / "home", args.work / "config"
    agent_dir.mkdir()
    home.mkdir()
    write_config(config, args)

    env = os.environ.copy()
    env.pop("WAYLAND_DISPLAY", None)
    env.update(
        REGIA_AGENT_DIR=str(agent_dir),
        REGIA_EDITOR_CONFIG_DIR=str(config),
        REGIA_PROJECT_DIR=str(args.project),
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        XDG_DATA_HOME=str(home / ".local/share"),
        XDG_CACHE_HOME=str(home / ".cache"),
        XDG_STATE_HOME=str(home / ".local/state"),
        RUST_BACKTRACE="1",
    )
    display_proc = child = None
    size = (WIDTH * args.scale, HEIGHT * args.scale)
    editor = Editor(args.bins / "regia", args.project, agent_dir)

    def launch(log_name: str) -> subprocess.Popen:
        """Starts the editor on the project and waits for its agent endpoint."""
        for stale in agent_dir.iterdir():
            stale.unlink()
        with (args.work / log_name).open("wb") as log:
            started = subprocess.Popen(
                [str(args.bins / "regia-editor"), "--project", str(args.project), "--normal-mode"],
                cwd=args.project,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
            )
        wait_for_agent(editor.regia, args.project, agent_dir, started, 300.0)
        resize_x11_windows(env["DISPLAY"], *size)
        return started

    try:
        display_proc, env["DISPLAY"] = start_xvfb(*size)
        print(f"DISPLAY={env['DISPLAY']} REGIA_AGENT_DIR={agent_dir}", flush=True)
        child = launch("build.log")
        build_level(editor, scene, args)
        # A clean exit, or the next start asks to restore the session.
        editor.attempt("quit.request")
        child.wait(timeout=120)
        child = launch("editor.log")
        known = editor.call("editor.layout_get")["layout"]["known_panels"]
        editor.call("editor.layout_apply", {"layout": layout(known)})
        editor.call("editor.open_level", {"path": LEVEL, "discard": True})
        frame(editor, args)
        # Read before the inspector scrolls: the editor reports a scrolled panel's body short.
        time.sleep(5.0)
        rects = panel_rects(editor.call("editor.layout_get"), args.scale)
        run_agent(editor, args)
        editor.attempt("editor.save_level")
        time.sleep(args.settle_secs)
        args.out.parent.mkdir(parents=True, exist_ok=True)
        editor.call("seeing.screenshot", {"timeout_ms": 180000}, args.out)
        (args.out.parent / "panels.json").write_text(
            json.dumps({"image": [WIDTH, HEIGHT], "panels": rects}, indent=2) + "\n", encoding="utf-8"
        )
        print(f"wrote {args.out}", flush=True)
        while args.hold and child.poll() is None and not (args.work / "stop").exists():
            time.sleep(1.0)
    except (RuntimeError, TimeoutError, KeyError, subprocess.TimeoutExpired) as error:
        print(f"error: {error!r}", file=sys.stderr, flush=True)
        while args.hold and child is not None and child.poll() is None and not (args.work / "stop").exists():
            time.sleep(1.0)
        return 1
    finally:
        terminate_child(child)
        terminate_child(display_proc)
    return 0


if __name__ == "__main__":
    sys.exit(main())

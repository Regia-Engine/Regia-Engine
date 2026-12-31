#!/usr/bin/env python3
"""Drive a Regia Engine sample or editor through the agent protocol to capture a settled PNG.

Starts the requested binary (optionally inside a private Xvfb display for windowed
builds), waits for its agent endpoint (`endpoint.json` and `token`), runs an ordered
list of JSON-RPC setup calls via `regia agent call`, waits for temporal convergence
(step calls or settle duration), captures the PNG via `seeing.screenshot`, and shuts
down only the child processes started by this script.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def start_xvfb(width: int, height: int) -> tuple[subprocess.Popen[bytes], str]:
    """Start an isolated Xvfb display at `width`x`height`x24 on a free display number."""
    for disp in range(140, 200):
        lock = Path(f"/tmp/.X{disp}-lock")
        if lock.exists():
            continue
        display = f":{disp}"
        proc = subprocess.Popen(
            ["Xvfb", display, "-screen", "0", f"{width}x{height}x24", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.4)
        if proc.poll() is None:
            return proc, display
    raise RuntimeError("no free X display between :140 and :199 for Xvfb")


def resize_x11_windows(display_name: str, width: int, height: int) -> None:
    """Resize all top-level windows on an isolated Xvfb display to `width`x`height`."""
    try:
        xlib = ctypes.cdll.LoadLibrary("libX11.so.6")
        xlib.XOpenDisplay.restype = ctypes.c_void_p
        xlib.XOpenDisplay.argtypes = [ctypes.c_char_p]
        xlib.XDefaultRootWindow.restype = ctypes.c_ulong
        xlib.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        xlib.XQueryTree.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
            ctypes.POINTER(ctypes.c_uint),
        ]
        xlib.XMoveResizeWindow.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_uint,
            ctypes.c_uint,
        ]
        xlib.XFree.argtypes = [ctypes.c_void_p]
        xlib.XFlush.argtypes = [ctypes.c_void_p]
        xlib.XCloseDisplay.argtypes = [ctypes.c_void_p]

        dpy = xlib.XOpenDisplay(display_name.encode("utf-8"))
        if not dpy:
            return
        try:
            root = xlib.XDefaultRootWindow(dpy)
            root_ret = ctypes.c_ulong()
            parent_ret = ctypes.c_ulong()
            children = ctypes.POINTER(ctypes.c_ulong)()
            nchildren = ctypes.c_uint(0)
            if xlib.XQueryTree(
                dpy,
                root,
                ctypes.byref(root_ret),
                ctypes.byref(parent_ret),
                ctypes.byref(children),
                ctypes.byref(nchildren),
            ):
                for i in range(nchildren.value):
                    xlib.XMoveResizeWindow(dpy, children[i], 0, 0, width, height)
                if children:
                    xlib.XFree(children)
            xlib.XFlush(dpy)
        finally:
            xlib.XCloseDisplay(dpy)
    except OSError:
        return


def call_agent(
    regia_bin: Path,
    project: Path,
    agent_dir: Path,
    method: str,
    params: dict | str,
    out_png: Path | None = None,
    timeout_s: float = 180.0,
) -> subprocess.CompletedProcess[str]:
    """Invoke `regia agent call` against the running app's private agent directory."""
    params_str = params if isinstance(params, str) else json.dumps(params)
    cmd = [str(regia_bin), "agent", "call", method, params_str, "--project", str(project)]
    if out_png is not None:
        cmd.extend(["--out", str(out_png)])
    env = os.environ.copy()
    env["REGIA_AGENT_DIR"] = str(agent_dir)
    return subprocess.run(cmd, env=env, text=True, capture_output=True, timeout=timeout_s)


def wait_for_agent(
    regia_bin: Path,
    project: Path,
    agent_dir: Path,
    child: subprocess.Popen[bytes],
    timeout_s: float,
) -> None:
    """Poll until `endpoint.json` and `token` exist and `agent.hello` succeeds."""
    deadline = time.monotonic() + timeout_s
    endpoint = agent_dir / "endpoint.json"
    token = agent_dir / "token"
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise RuntimeError(f"target process exited early with code {child.returncode}")
        if endpoint.is_file() and token.is_file():
            res = call_agent(regia_bin, project, agent_dir, "agent.hello", {}, timeout_s=15.0)
            if res.returncode == 0:
                return
        time.sleep(0.25)
    raise TimeoutError(f"agent endpoint did not become ready within {timeout_s:.0f}s")


def terminate_child(proc: subprocess.Popen[bytes] | None) -> None:
    """Stop a child process started by this script cleanly, escalating only if needed."""
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=8.0)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5.0)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--regia-bin", type=Path, required=True, help="Path to the `regia` CLI binary")
    parser.add_argument("--bin", dest="target_bin", type=Path, required=True, help="Path to sample or editor binary")
    parser.add_argument("--project", type=Path, required=True, help="Project directory passed to `regia agent call`")
    parser.add_argument("--out", type=Path, required=True, help="Output PNG path")
    parser.add_argument("--arg", action="append", default=[], help="Argument forwarded to the target binary (repeatable)")
    parser.add_argument("--call", action="append", default=[], help="Setup RPC as METHOD=JSON (repeatable)")
    parser.add_argument("--screenshot-params", default="{}", help="JSON params for `seeing.screenshot`")
    parser.add_argument("--xvfb", default="", help="Start private Xvfb at WxH (e.g. 2560x1440)")
    parser.add_argument("--editor-window-size", default="", help="Pre-seed editor_window_state.ron with WxH")
    parser.add_argument("--editor-level", default="", help="Optional project-relative level path for editor_window_state.ron")
    parser.add_argument("--select-name", default="", help="Select an entity by name via scene.list + editor.select")
    parser.add_argument("--focus-selected", action="store_true", help="Frame the selected entity in the editor viewport")
    parser.add_argument("--lavapipe", action="store_true", help="Force Mesa lavapipe Vulkan ICD for Xvfb window presentation")
    parser.add_argument("--settle-secs", type=float, default=3.0, help="Seconds to wait before capture for temporal convergence")
    parser.add_argument("--warmup-shots", type=int, default=1, help="Discard initial screenshots before final capture")
    parser.add_argument("--connect-timeout", type=float, default=180.0, help="Seconds to wait for agent.hello")
    parser.add_argument("--cwd", type=Path, default=None, help="Working directory for the target binary")
    parser.add_argument("--log", type=Path, default=None, help="Optional log file for target stdout/stderr")
    args = parser.parse_args()

    work = Path(tempfile.mkdtemp(prefix="regia-beauty-"))
    agent_dir = work / "agent"
    home_dir = work / "home"
    agent_dir.mkdir(parents=True, exist_ok=True)
    home_dir.mkdir(parents=True, exist_ok=True)
    for sub in (".config", ".local/share", ".cache", ".local/state"):
        (home_dir / sub).mkdir(parents=True, exist_ok=True)

    xvfb_proc = None
    display = None
    target_proc = None
    log_fp = None
    try:
        env = os.environ.copy()
        editor_cfg = work / "editor-config"
        editor_cfg.mkdir(parents=True, exist_ok=True)
        if args.editor_window_size:
            ew, eh = (int(v) for v in args.editor_window_size.lower().split("x", 1))
            proj_key = str(args.project.resolve())
            level_ron = f'Some("{args.editor_level}")' if args.editor_level else "None"
            state_ron = (
                "(\n"
                "    format_version: 1,\n"
                "    projects: {\n"
                f'        "{proj_key}": (\n'
                "            monitor: None,\n"
                "            position: Some((0, 0)),\n"
                f"            size: ({ew}, {eh}),\n"
                "            fullscreen: false,\n"
                "            maximized: false,\n"
                f"            level: {level_ron},\n"
                "            asset_tabs: [],\n"
                "        ),\n"
                "    },\n"
                f'    order: ["{proj_key}"],\n'
                ")\n"
            )
            (editor_cfg / "editor_window_state.ron").write_text(state_ron, encoding="utf-8")

        env["REGIA_AGENT_DIR"] = str(agent_dir)
        env["REGIA_EDITOR_CONFIG_DIR"] = str(editor_cfg)
        env["REGIA_PROJECT_DIR"] = str(args.project)
        env["HOME"] = str(home_dir)
        env["XDG_CONFIG_HOME"] = str(home_dir / ".config")
        env["XDG_DATA_HOME"] = str(home_dir / ".local/share")
        env["XDG_CACHE_HOME"] = str(home_dir / ".cache")
        env["XDG_STATE_HOME"] = str(home_dir / ".local/state")
        env["RUST_BACKTRACE"] = "1"
        if args.lavapipe:
            env["VK_ICD_FILENAMES"] = "/usr/share/vulkan/icd.d/lvp_icd.json"
            env["VK_LOADER_DRIVERS_SELECT"] = "*lvp*"
            env["REGIA_GPU_STRICT"] = "0"
            for key in ("CUDA_VISIBLE_DEVICES", "REGIA_GPU_UUID", "FERRITE_GPU_UUID"):
                env.pop(key, None)

        if args.xvfb:
            w_str, h_str = args.xvfb.lower().split("x", 1)
            xvfb_proc, display = start_xvfb(int(w_str), int(h_str))
            env["DISPLAY"] = display
            env.pop("WAYLAND_DISPLAY", None)

        log_path = args.log or (work / "target.log")
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_fp = log_path.open("wb")
        cmd = [str(args.target_bin), *args.arg]
        target_proc = subprocess.Popen(
            cmd,
            cwd=str(args.cwd or args.project),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log_fp,
            stderr=subprocess.STDOUT,
        )

        wait_for_agent(args.regia_bin, args.project, agent_dir, target_proc, args.connect_timeout)

        if args.xvfb and display is not None:
            w_str, h_str = args.xvfb.lower().split("x", 1)
            resize_x11_windows(display, int(w_str), int(h_str))
            time.sleep(0.5)

        for spec in args.call:
            if "=" in spec:
                method, payload = spec.split("=", 1)
            else:
                method, payload = spec, "{}"
            res = call_agent(args.regia_bin, args.project, agent_dir, method, payload, timeout_s=120.0)
            if res.returncode != 0:
                print(f"warning: {method} returned {res.returncode}: {res.stderr.strip()}", file=sys.stderr)

        if args.select_name:
            listed = call_agent(
                args.regia_bin,
                args.project,
                agent_dir,
                "scene.query_entities",
                {"name": args.select_name},
                timeout_s=30.0,
            )
            if listed.returncode == 0:
                try:
                    entities = json.loads(listed.stdout).get("entities", [])
                    match = next((e for e in entities if e.get("name") == args.select_name), None)
                    eid = None if match is None else (match.get("entity") or match.get("id"))
                    if eid is not None:
                        sel = call_agent(
                            args.regia_bin,
                            args.project,
                            agent_dir,
                            "editor.select",
                            {"entities": [eid]},
                            timeout_s=30.0,
                        )
                        if sel.returncode != 0:
                            print(f"warning: editor.select failed: {sel.stderr.strip()}", file=sys.stderr)
                        if args.focus_selected:
                            call_agent(
                                args.regia_bin,
                                args.project,
                                agent_dir,
                                "editor.focus",
                                {"entities": [eid]},
                                timeout_s=30.0,
                            )
                    else:
                        print(f"warning: entity {args.select_name!r} not found in scene.query_entities", file=sys.stderr)
                except json.JSONDecodeError as exc:
                    print(f"warning: could not parse scene.query_entities JSON: {exc}", file=sys.stderr)
            else:
                print(f"warning: scene.query_entities failed: {listed.stderr.strip()}", file=sys.stderr)

        if args.settle_secs > 0:
            time.sleep(args.settle_secs)

        warmup_path = work / "warmup.png"
        for _ in range(max(0, args.warmup_shots)):
            res = call_agent(
                args.regia_bin,
                args.project,
                agent_dir,
                "seeing.screenshot",
                args.screenshot_params,
                out_png=warmup_path,
                timeout_s=240.0,
            )
            if res.returncode != 0:
                print(f"warning: warmup screenshot failed: {res.stderr.strip()}", file=sys.stderr)
            time.sleep(0.5)

        args.out.parent.mkdir(parents=True, exist_ok=True)
        res = call_agent(
            args.regia_bin,
            args.project,
            agent_dir,
            "seeing.screenshot",
            args.screenshot_params,
            out_png=args.out,
            timeout_s=240.0,
        )
        if res.returncode != 0:
            print(f"error: seeing.screenshot failed: {res.stderr.strip()}", file=sys.stderr)
            if log_path.is_file():
                tail = log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
                print(f"--- target log tail ---\n{tail}", file=sys.stderr)
            return 1
        print(res.stdout.strip())

        call_agent(args.regia_bin, args.project, agent_dir, "agent.shutdown", {}, timeout_s=10.0)
        try:
            target_proc.wait(timeout=8.0)
        except subprocess.TimeoutExpired:
            pass
        return 0
    finally:
        terminate_child(target_proc)
        terminate_child(xvfb_proc)
        if log_fp is not None:
            log_fp.close()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())

// SPDX-License-Identifier: MPL-2.0
//! User-configured model-provider texture staging and explicit publication (spec 138).

use std::io::Cursor;
use std::path::{Path, PathBuf};

use regia_agent::LocalReply;
use regia_agent::protocol::{INVALID_PARAMS, Response, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_PNG: usize = 16 * 1024 * 1024;
const MAX_SIDE: u32 = 4096;
type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

#[derive(Clone)]
struct Provider {
    tool: String,
    method: String,
    model: String,
}

struct Pending {
    receiver: crossbeam_channel::Receiver<Response>,
    provider: Provider,
    seed: u64,
    prompt_hash: String,
}

struct Staged {
    png: Vec<u8>,
    digest: String,
    width: u32,
    height: u32,
    provider: Provider,
    seed: u64,
    prompt_hash: String,
    license: String,
}

#[derive(Resource, Default)]
struct Session {
    root: Option<PathBuf>,
    requested_root: Option<PathBuf>,
    provider: Option<Provider>,
    pending: Option<Pending>,
    staged: Option<Staged>,
    error: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Params {
    action: Option<String>,
    tool: Option<String>,
    method: Option<String>,
    model: Option<String>,
    clear: bool,
    prompt: Option<String>,
    seed: u64,
    name: Option<String>,
    confirm: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderOutput {
    path: String,
    license: String,
}

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message,
        "see book/agents/generative-assets.md",
    )
}

fn sync_project(world: &World, session: &mut Session) {
    let requested = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_deref());
    if session.requested_root.as_deref() == requested {
        return;
    }
    let root = requested.and_then(|path| path.canonicalize().ok());
    let requested_root = requested.map(Path::to_path_buf);
    if session.root != root {
        *session = Session {
            root,
            requested_root,
            ..Session::default()
        };
    } else {
        session.requested_root = requested_root;
    }
}

fn state(session: &Session) -> Value {
    let mut result = json!({"configured":session.provider.is_some(),"state":if session.pending.is_some(){"pending"}else if session.staged.is_some(){"staged"}else if session.error.is_some(){"failed"}else{"idle"}});
    if let Some(provider) = &session.provider {
        result["provider"] = json!({"tool":provider.tool,"method":provider.method,"model":provider.model});
    }
    if let Some(staged) = &session.staged {
        result["asset"] = json!({"width":staged.width,"height":staged.height,"bytes":staged.png.len(),"digest":staged.digest,"license":staged.license,"seed":staged.seed,"model":staged.provider.model});
    }
    if let Some(error) = &session.error {
        result["error"] = json!(error);
    }
    result
}

fn short(value: Option<String>) -> Result<String, RpcError> {
    value
        .filter(|s| !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        .ok_or_else(|| {
            bad(
                "generative_bad_params",
                "tool, method and model must each contain 1–128 printable bytes",
            )
        })
}

fn no_links(root: &Path, relative: &Path) -> Result<(), RpcError> {
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        if current
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(bad("generative_bad_path", "symbolic links are not accepted"));
        }
    }
    Ok(())
}

fn stage(
    root: &Path,
    provider: Provider,
    seed: u64,
    prompt_hash: String,
    result: Value,
) -> Result<Staged, RpcError> {
    let _span = tracing::info_span!("generative_asset_validate").entered();
    let output: ProviderOutput = serde_json::from_value(result).map_err(|_| {
        bad(
            "generative_bad_output",
            "provider must return only path and license",
        )
    })?;
    if output.license.trim().is_empty()
        || output.license.len() > 256
        || output.license.chars().any(char::is_control)
    {
        return Err(bad(
            "generative_bad_output",
            "provider license must contain 1–256 printable bytes",
        ));
    }
    let relative = regia_core::project_path::check_relative(&output.path)
        .map_err(|_| bad("generative_bad_path", "provider output must be project-relative"))?;
    if !relative.starts_with(Path::new(".regia/generative"))
        || relative.extension().is_none_or(|e| e != "png")
    {
        return Err(bad(
            "generative_bad_path",
            "provider output must be a PNG under .regia/generative/",
        ));
    }
    no_links(root, &relative)?;
    let path = regia_core::project_path::resolve_read(root, &output.path).map_err(|_| {
        bad(
            "generative_bad_path",
            "provider output must remain inside the project",
        )
    })?;
    if !path.is_file() {
        return Err(bad(
            "generative_bad_path",
            "provider output must be a regular file",
        ));
    }
    let bytes = regia_agent::req_path::read_file_capped(&path, MAX_PNG as u64).map_err(|_| {
        bad(
            "generative_bad_output",
            "provider PNG is missing or exceeds 16 MiB",
        )
    })?;
    let mut decoder = png::Decoder::new(Cursor::new(&bytes));
    decoder.set_limits(png::Limits {
        bytes: 64 * 1024 * 1024,
    });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|_| bad("generative_bad_output", "invalid PNG"))?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_SIDE
        || info.height > MAX_SIDE
        || info.animation_control.is_some()
    {
        return Err(bad(
            "generative_bad_output",
            "PNG must be static and at most 4096 pixels per side",
        ));
    }
    let buffer_size = reader
        .output_buffer_size()
        .filter(|size| *size <= 64 * 1024 * 1024)
        .ok_or_else(|| {
            bad(
                "generative_bad_output",
                "decoded PNG exceeds the allocation limit",
            )
        })?;
    let mut decoded = vec![0; buffer_size];
    let frame = reader
        .next_frame(&mut decoded)
        .map_err(|_| bad("generative_bad_output", "corrupt PNG"))?;
    reader
        .finish()
        .map_err(|_| bad("generative_bad_output", "truncated PNG"))?;
    let (width, height) = (frame.width, frame.height);
    let source = &decoded[..frame.buffer_size()];
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    match frame.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(source),
        png::ColorType::Rgb => {
            for pixel in source.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &gray in source {
                rgba.extend_from_slice(&[gray, gray, gray, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for pixel in source.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
        }
        png::ColorType::Indexed => return Err(bad("generative_bad_output", "PNG palette was not expanded")),
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|_| bad("generative_bad_output", "PNG encoding failed"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|_| bad("generative_bad_output", "PNG encoding failed"))?;
        writer
            .finish()
            .map_err(|_| bad("generative_bad_output", "PNG encoding failed"))?;
    }
    if png.len() > MAX_PNG {
        return Err(bad("generative_bad_output", "canonical PNG exceeds 16 MiB"));
    }
    let digest = blake3::hash(&png).to_hex().to_string();
    Ok(Staged {
        png,
        digest,
        width,
        height,
        provider,
        seed,
        prompt_hash,
        license: output.license,
    })
}

fn complete(
    session: &mut Session,
    provider: Provider,
    seed: u64,
    prompt_hash: String,
    result: Result<Value, RpcError>,
) {
    let staged = session
        .root
        .as_deref()
        .ok_or_else(|| bad("generative_no_project", "open a project"))
        .and_then(|root| {
            result
                .map_err(|_| bad("generative_provider_failed", "provider request failed"))
                .and_then(|value| stage(root, provider, seed, prompt_hash, value))
        });
    match staged {
        Ok(staged) => {
            session.staged = Some(staged);
            session.error = None;
        }
        Err(error) => {
            session.error = Some(
                error
                    .data
                    .and_then(|v| v.get("code").cloned())
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "generative_provider_failed".into()),
            )
        }
    }
}

fn poll(session: &mut Session) {
    let Some(pending) = session.pending.take() else {
        return;
    };
    match pending.receiver.try_recv() {
        Ok(response) => complete(
            session,
            pending.provider,
            pending.seed,
            pending.prompt_hash,
            response.result.ok_or_else(|| {
                response
                    .error
                    .unwrap_or_else(|| bad("generative_provider_failed", "provider returned no result"))
            }),
        ),
        Err(crossbeam_channel::TryRecvError::Empty) => session.pending = Some(pending),
        Err(crossbeam_channel::TryRecvError::Disconnected) => {
            session.error = Some("generative_provider_failed".into())
        }
    }
}

/// Polls a configured provider without waiting. Project changes discard session-local state.
pub fn tick(world: &mut World) {
    let _span = tracing::trace_span!("generative_asset_poll").entered();
    let Some(mut session) = world.remove_resource::<Session>() else {
        return;
    };
    sync_project(world, &mut session);
    poll(&mut session);
    world.insert_resource(session);
}

fn accept(root: &Path, staged: &Staged, name: &str) -> Result<Value, RpcError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(bad(
            "generative_bad_params",
            "name must contain 1–64 ASCII letters, digits, _ or -",
        ));
    }
    let relative = format!("assets/generated/{name}");
    let destination = regia_core::project_path::resolve_write(root, &relative)
        .map_err(|_| bad("generative_bad_path", "destination is outside the project"))?;
    no_links(root, Path::new(&relative))?;
    if destination.symlink_metadata().is_ok() {
        return Err(bad("generative_exists", "destination already exists"));
    }
    let staging_rel = format!(".regia/generative/publish_{}", regia_agent::endpoint::new_token());
    let staging = regia_core::project_path::resolve_write(root, &staging_rel)
        .map_err(|_| bad("generative_bad_path", "staging is outside the project"))?;
    no_links(root, Path::new(&staging_rel))?;
    let mut meta = regia_asset::MetaSidecar::new("png", regia_asset::AssetId::new_random());
    meta.provenance = Some(regia_asset::Provenance {
        tool: regia_asset::ProvenanceTool::Generator,
        generator: Some("model-provider".into()),
        seed: Some(staged.seed),
        model: Some(staged.provider.model.clone()),
        extensions: [
            ("provider_tool".into(), staged.provider.tool.clone()),
            ("provider_method".into(), staged.provider.method.clone()),
            ("license".into(), staged.license.clone()),
            ("prompt_blake3".into(), staged.prompt_hash.clone()),
        ]
        .into(),
        ..regia_asset::Provenance::default()
    });
    let text = meta
        .to_ron_string()
        .map_err(|_| bad("generative_io", "could not serialize provenance"))?;
    let publish = || -> Result<(), std::io::Error> {
        std::fs::create_dir_all(
            staging
                .parent()
                .ok_or_else(|| std::io::Error::other("missing staging parent"))?,
        )?;
        std::fs::create_dir(&staging)?;
        std::fs::write(staging.join(format!("{name}.png")), &staged.png)?;
        std::fs::write(staging.join(format!("{name}.png.meta")), text.as_bytes())?;
        std::fs::create_dir_all(
            destination
                .parent()
                .ok_or_else(|| std::io::Error::other("missing destination parent"))?,
        )?;
        if destination.symlink_metadata().is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination exists",
            ));
        }
        std::fs::rename(&staging, &destination)
    };
    let result = publish();
    if staging.is_dir() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result.map_err(|_| {
        bad(
            "generative_io",
            "could not publish new asset; existing assets retained",
        )
    })?;
    Ok(
        json!({"state":"accepted","path":format!("{relative}/{name}.png"),"asset_id":meta.id.to_string(),"reviewer":"pending"}),
    )
}

fn handle(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let args: Params = serde_json::from_value(params.clone())
        .map_err(|_| bad("generative_bad_params", "unknown field or invalid parameter type"))?;
    let mut session = world.remove_resource::<Session>().unwrap_or_default();
    sync_project(world, &mut session);
    poll(&mut session);
    let result = (|| match args.action.as_deref().unwrap_or("status") {
        "status" => Ok(state(&session)),
        "discard" => {
            session.pending = None;
            session.staged = None;
            session.error = None;
            Ok(state(&session))
        }
        "configure" => {
            if session.pending.is_some() || session.staged.is_some() {
                return Err(bad(
                    "generative_busy",
                    "discard or accept the current request first",
                ));
            }
            session.provider = if args.clear {
                None
            } else {
                Some(Provider {
                    tool: short(args.tool)?,
                    method: short(args.method)?,
                    model: short(args.model)?,
                })
            };
            session.error = None;
            Ok(state(&session))
        }
        "start" => {
            let provider = session.provider.clone().ok_or_else(|| {
                bad(
                    "generative_no_provider",
                    "configure an external model provider first",
                )
            })?;
            if session.pending.is_some() || session.staged.is_some() {
                return Err(bad(
                    "generative_busy",
                    "discard or accept the current request first",
                ));
            }
            if session.root.is_none() {
                return Err(bad("generative_no_project", "open a project"));
            }
            let prompt = args
                .prompt
                .filter(|p| !p.trim().is_empty() && p.len() <= 4096)
                .ok_or_else(|| bad("generative_bad_params", "prompt must contain 1–4096 bytes"))?;
            let hash = blake3::hash(prompt.as_bytes()).to_hex().to_string();
            session.error = None;
            match regia_agent::call_local(
                world,
                "editor.tool_call",
                json!({"tool":provider.tool,"method":provider.method,"params":{"prompt":prompt,"model":provider.model,"seed":args.seed},"timeout_ms":120000}),
                Some("editor:generative"),
            ) {
                LocalReply::Done(result) => complete(&mut session, provider, args.seed, hash, result),
                LocalReply::Pending(receiver) => {
                    session.pending = Some(Pending {
                        receiver,
                        provider,
                        seed: args.seed,
                        prompt_hash: hash,
                    })
                }
            }
            Ok(state(&session))
        }
        "accept" => {
            if !args.confirm {
                return Err(bad(
                    "generative_confirmation_required",
                    "review the staged result and set confirm:true",
                ));
            }
            let permissions = world
                .get_resource::<regia_agent::AgentPermissions>()
                .cloned()
                .unwrap_or_default();
            if !permissions.allows(Permission::Assets) {
                return Err(permissions.denied_error(Permission::Assets));
            }
            let staged = session
                .staged
                .as_ref()
                .ok_or_else(|| bad("generative_not_staged", "wait for a staged result"))?;
            let root = session
                .root
                .as_deref()
                .ok_or_else(|| bad("generative_no_project", "open a project"))?;
            let name = args
                .name
                .as_deref()
                .ok_or_else(|| bad("generative_bad_params", "name is required"))?;
            let result = accept(root, staged, name)?;
            session.staged = None;
            Ok(result)
        }
        _ => Err(bad("generative_bad_params", "unknown workflow action")),
    })();
    world.insert_resource(session);
    result
}

/// Agent control of the same provider workflow the editor window exposes.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.generative_asset",
            tool: "generative_asset",
            description: "Configure a user model-provider tool, generate a PNG into review staging, inspect, discard or explicitly accept a new source asset. No bundled model or credentials.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "status, configure, start, discard or accept.",
                },
                ParamSchema {
                    name: "tool",
                    kind: "string",
                    required: false,
                    description: "Configured external editor tool id.",
                },
                ParamSchema {
                    name: "method",
                    kind: "string",
                    required: false,
                    description: "Provider's declared method.",
                },
                ParamSchema {
                    name: "model",
                    kind: "string",
                    required: false,
                    description: "Provider model identifier; never credentials.",
                },
                ParamSchema {
                    name: "clear",
                    kind: "boolean",
                    required: false,
                    description: "Remove provider configuration.",
                },
                ParamSchema {
                    name: "prompt",
                    kind: "string",
                    required: false,
                    description: "Generation prompt, at most 4096 bytes; not persisted.",
                },
                ParamSchema {
                    name: "seed",
                    kind: "integer",
                    required: false,
                    description: "Provider seed, default 0.",
                },
                ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "New asset folder/name on accept.",
                },
                ParamSchema {
                    name: "confirm",
                    kind: "boolean",
                    required: false,
                    description: "Explicit approval after reviewing the staged result.",
                },
            ],
            result: "{ state, configured?, provider?, asset?, error?, path?, asset_id?, reviewer? }",
            mutating: true,
            permission: Permission::Tools,
        },
        handle as Handler,
    )]
}

#[derive(Resource, Default)]
struct Form {
    open: bool,
    tool: String,
    method: String,
    model: String,
    prompt: String,
    seed: u64,
    name: String,
    message: String,
    preview: Option<(String, egui::TextureHandle)>,
}

/// Adds the keyboard-accessible workflow entry to the Tools panel.
pub fn entry(ui: &mut egui::Ui, world: &mut World) {
    if ui
        .button(tr!("ed-generative-asset-open", "Generative assets…"))
        .clicked()
    {
        world.get_resource_or_insert_with(Form::default).open = true;
    }
}

/// Draws provider configuration, the staged PNG preview and explicit accept/discard controls.
pub fn show_window(ctx: &egui::Context, world: &mut World) {
    let _span = tracing::trace_span!("generative_asset_window").entered();
    let Some(mut form) = world.remove_resource::<Form>() else {
        return;
    };
    if !form.open {
        world.insert_resource(form);
        return;
    }
    tick(world);
    let status = world
        .get_resource::<Session>()
        .map(state)
        .unwrap_or_else(|| state(&Session::default()));
    let staged = world.get_resource::<Session>().and_then(|s| s.staged.as_ref());
    if let Some(staged) = staged {
        let digest = staged.digest.clone();
        if form.preview.as_ref().is_none_or(|(old, _)| old != &digest)
            && let Ok(image) = image::load_from_memory_with_format(&staged.png, image::ImageFormat::Png)
        {
            let rgba = image.into_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            form.preview = Some((
                digest,
                ctx.load_texture(
                    "generative_asset_preview",
                    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                    egui::TextureOptions::LINEAR,
                ),
            ));
        }
    } else {
        form.preview = None;
    }
    let mut open = form.open;
    let mut action = None;
    egui::Window::new(tr!("ed-generative-asset-title", "Generative assets")).open(&mut open).show(ctx,|ui| {
        ui.label(tr!("ed-generative-asset-provider-trust", "Use a trusted model-provider tool. Credentials stay with that tool."));
        for (label,value) in [(tr!("ed-generative-asset-tool", "Provider tool"),&mut form.tool),(tr!("ed-generative-asset-method", "Provider method"),&mut form.method),(tr!("ed-generative-asset-model", "Model"),&mut form.model)] {
            ui.horizontal(|ui| {ui.label(label);ui.text_edit_singleline(value);});
        }
        ui.horizontal(|ui| {
            if ui.button(tr!("ed-generative-asset-configure", "Configure")).clicked() { action=Some(json!({"action":"configure","tool":form.tool,"method":form.method,"model":form.model})); }
            if ui.button(tr!("ed-generative-asset-clear-provider", "Clear provider")).clicked() {action=Some(json!({"action":"configure","clear":true}));}
        });
        ui.label(tr!("ed-generative-asset-prompt", "Prompt (sent to the configured provider)"));
        ui.text_edit_multiline(&mut form.prompt);
        ui.horizontal(|ui| {ui.label(tr!("ed-generative-asset-seed", "Seed"));ui.add(egui::DragValue::new(&mut form.seed));});
        if ui.button(tr!("ed-generative-asset-generate", "Generate texture")).clicked() {action=Some(json!({"action":"start","prompt":form.prompt,"seed":form.seed}));}
        ui.label(tr!("ed-generative-asset-state", "State: { $state }", state = status["state"].as_str().unwrap_or("idle")));
        if let Some(asset)=status.get("asset") {
            ui.label(tr!("ed-generative-asset-dimensions", "{ $width } × { $height } pixels; { $bytes } bytes", width = asset["width"], height = asset["height"], bytes = asset["bytes"]));
            ui.label(tr!("ed-generative-asset-license", "Provider license: { $license }", license = asset["license"]));
            if let Some((_,texture))=&form.preview {ui.add(egui::Image::new(texture).max_size(egui::vec2(384.0,384.0)));}
            ui.horizontal(|ui| {ui.label(tr!("ed-generative-asset-new-name", "New asset name"));ui.text_edit_singleline(&mut form.name);});
            if ui.button(tr!("ed-generative-asset-accept", "Accept as new asset")).clicked() {action=Some(json!({"action":"accept","name":form.name,"confirm":true}));}
            ui.weak(tr!("ed-generative-asset-review", "Review the image and its rights before accepting. Provenance stays pending."));
        }
        if ui.button(tr!("ed-generative-asset-discard", "Discard request/result")).clicked() {action=Some(json!({"action":"discard"}));}
        if let Some(error)=status.get("error") {ui.label(error.to_string());}
        ui.label(&form.message);
    });
    if let Some(action) = action {
        form.message = match handle(world, &action) {
            Ok(result) => result["state"].as_str().unwrap_or("updated").to_owned(),
            Err(e) => e.message,
        };
    }
    form.open = open;
    if status["state"] == "pending" {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
    world.insert_resource(form);
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::extension::DeferredReply;

    #[derive(Resource)]
    struct Answer {
        reply: DeferredReply,
        params: Value,
    }

    fn provider(world: &mut World, params: &Value, reply: DeferredReply) -> Result<(), RpcError> {
        world.insert_resource(Answer {
            reply,
            params: params.clone(),
        });
        Ok(())
    }

    fn world(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        crate::agent_ext::install(&mut world);
        let (schema, _) = crate::tools::agent::deferred_methods()
            .into_iter()
            .find(|(s, _)| s.name == "editor.tool_call")
            .expect("tool call");
        world
            .resource_mut::<regia_agent::extension::AgentExtension>()
            .register_deferred(schema, provider);
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.permissions.insert("tools".into());
        world.insert_resource(permissions);
        world
    }

    fn source(root: &Path) -> String {
        std::fs::create_dir_all(root.join(".regia/generative")).expect("staging");
        let path = ".regia/generative/provider.png";
        let mut bytes = vec![];
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("header");
            writer.write_image_data(&[10, 20, 30, 255]).expect("pixel");
            writer.finish().expect("finish");
        }
        std::fs::write(root.join(path), bytes).expect("source");
        path.into()
    }

    fn configure(world: &mut World) {
        handle(world,&json!({"action":"configure","tool":"local-provider","method":"texture.generate","model":"user-model"})).expect("configure");
    }

    #[test]
    fn generative_provider_stage_accept_preserves_reviewed_bytes_and_provenance() {
        let root = regia_test_utils::TempDir::new("generative_workflow");
        let path = source(&root);
        let mut world = world(&root);
        configure(&mut world);
        assert_eq!(
            handle(
                &mut world,
                &json!({"action":"start","prompt":"stone tiles","seed":17})
            )
            .expect("start")["state"],
            "pending"
        );
        let answer = world
            .remove_resource::<Answer>()
            .expect("provider received request");
        assert_eq!(
            answer.params["params"],
            json!({"prompt":"stone tiles","model":"user-model","seed":17})
        );
        assert!(answer.reply.send(Ok(json!({"path":path,"license":"CC0-1.0"}))));
        tick(&mut world);
        let staged = handle(&mut world, &json!({})).expect("stage");
        assert_eq!(staged["state"], "staged");
        assert_eq!(staged["asset"]["width"], 1);
        assert!(!staged.to_string().contains("stone tiles"));
        assert!(handle(&mut world, &json!({"action":"accept","name":"stone"})).is_err());
        std::fs::write(root.join(&path), b"changed after review").expect("replace provider output");
        let accepted = handle(
            &mut world,
            &json!({"action":"accept","name":"stone","confirm":true}),
        )
        .expect("accept");
        let asset = root.join(accepted["path"].as_str().expect("present"));
        let image = image::load_from_memory(&std::fs::read(&asset).expect("published"))
            .expect("valid PNG")
            .into_rgba8();
        assert_eq!(image.get_pixel(0, 0).0, [10, 20, 30, 255]);
        let meta_bytes = std::fs::read(regia_asset::meta_path_for(&asset)).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&meta_bytes).expect("provenance");
        let provenance = meta.provenance.expect("present");
        assert_eq!(provenance.model.as_deref(), Some("user-model"));
        assert_eq!(provenance.seed, Some(17));
        assert_eq!(provenance.reviewer, regia_asset::ReviewerState::Pending);
        assert_eq!(provenance.extensions["license"], "CC0-1.0");
        assert!(
            !String::from_utf8(meta_bytes)
                .expect("RON")
                .contains("stone tiles")
        );
        assert!(
            handle(
                &mut world,
                &json!({"action":"accept","name":"stone","confirm":true})
            )
            .is_err()
        );
    }

    #[test]
    fn generative_discard_ignores_late_replies_and_project_change_drops_provider() {
        let root = regia_test_utils::TempDir::new("generative_cancel");
        let path = source(&root);
        let mut world = world(&root);
        configure(&mut world);
        handle(&mut world, &json!({"action":"start","prompt":"test"})).expect("start");
        let answer = world.remove_resource::<Answer>().expect("request");
        handle(&mut world, &json!({"action":"discard"})).expect("discard");
        assert!(!answer.reply.send(Ok(json!({"path":path,"license":"CC0-1.0"}))));
        tick(&mut world);
        assert_eq!(handle(&mut world, &json!({})).expect("idle")["state"], "idle");
        let other = regia_test_utils::TempDir::new("generative_other_project");
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some(other.to_path_buf());
        tick(&mut world);
        assert_eq!(
            handle(&mut world, &json!({})).expect("reset")["configured"],
            false
        );
        assert!(!root.join("assets").exists());
        assert!(!other.join("assets").exists());
    }

    #[test]
    fn generative_validation_refuses_bad_outputs_and_preserves_existing_files() {
        let root = regia_test_utils::TempDir::new("generative_bad_output");
        let path = source(&root);
        let provider = Provider {
            tool: "provider".into(),
            method: "generate".into(),
            model: "model".into(),
        };
        for output in [
            json!({"path":"../escape.png","license":"CC0-1.0"}),
            json!({"path":path}),
            json!({"path":path,"license":""}),
            json!({"path":path,"license":"CC0-1.0","api_key":"refuse-this-field"}),
        ] {
            assert!(stage(&root, provider.clone(), 0, String::new(), output).is_err());
        }
        let staged = stage(
            &root,
            provider.clone(),
            0,
            String::new(),
            json!({"path":path,"license":"CC0-1.0"}),
        )
        .expect("stage");
        std::fs::create_dir_all(root.join("assets/generated/taken")).expect("existing");
        std::fs::write(root.join("assets/generated/taken/keep"), b"keep").expect("existing file");
        assert!(accept(&root, &staged, "taken").is_err());
        assert_eq!(
            std::fs::read(root.join("assets/generated/taken/keep")).expect("retained"),
            b"keep"
        );
        std::fs::write(root.join(&path), b"not PNG").expect("corrupt");
        assert!(
            stage(
                &root,
                provider,
                0,
                String::new(),
                json!({"path":path,"license":"CC0-1.0"})
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn generative_validation_refuses_symlinked_provider_files() {
        let root = regia_test_utils::TempDir::new("generative_symlink");
        let path = source(&root);
        std::os::unix::fs::symlink(root.join(&path), root.join(".regia/generative/link.png")).expect("link");
        let provider = Provider {
            tool: "provider".into(),
            method: "generate".into(),
            model: "model".into(),
        };
        assert!(
            stage(
                &root,
                provider,
                0,
                String::new(),
                json!({"path":".regia/generative/link.png","license":"CC0-1.0"})
            )
            .is_err()
        );
    }
}

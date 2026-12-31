// SPDX-License-Identifier: MPL-2.0
//! Resolve the live handles while they are valid and keep only portable pipeline inputs.

use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use wgpu::hal::{
    self,
    pipeline_observer::{Observer, identity},
};

type ShaderTable = BTreeMap<String, Shader>;

#[derive(Default)]
struct DeviceLog {
    engine_device: Option<u64>,
    groups: HashMap<usize, Vec<wgpu::BindGroupLayoutEntry>>,
    layouts: HashMap<usize, Result<Layout, String>>,
    pending_modules: HashMap<u64, Result<String, String>>,
    modules: HashMap<usize, Result<String, String>>,
    shaders: ShaderTable,
    pipelines: BTreeMap<[u8; 32], Pipeline>,
    error: Option<String>,
}

type Devices = Mutex<HashMap<usize, DeviceLog>>;
static CURRENT: Mutex<Option<Arc<Devices>>> = Mutex::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static TOKEN: AtomicU64 = AtomicU64::new(1);

struct Sink;

pub(super) struct Session(Arc<Devices>);

impl Session {
    pub(super) fn start() -> Result<Self, PrepareError> {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_some() {
            return Err(PrepareError::Warm(
                "a scene prepare capture is already active".into(),
            ));
        }
        let devices = Arc::new(Devices::default());
        hal::pipeline_observer::install(&Sink);
        *current = Some(devices.clone());
        ACTIVE.store(true, Ordering::Release);
        Ok(Self(devices))
    }

    pub(super) fn finish(&self, device: &RenderDevice) -> Result<(ShaderTable, Vec<Pipeline>), String> {
        let native = device_identity(device).ok_or("device backend does not support pipeline recording")?;
        let mut log = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&native)
            .ok_or("no pipelines observed for this device; start recording before creating it")?;
        if log.engine_device != Some(device.device_id()) {
            return Err("recording must start before creating the scene device".into());
        }
        if let Some(error) = log.error {
            return Err(error);
        }
        if log.pipelines.is_empty() {
            return Err("scene prepare captured no pipelines".into());
        }
        let pipelines: Vec<_> = log.pipelines.into_values().collect();
        let used: std::collections::HashSet<_> = pipelines
            .iter()
            .flat_map(Pipeline::stages)
            .map(|stage| stage.shader.as_str())
            .collect();
        log.shaders.retain(|key, _| used.contains(key.as_str()));
        Ok((log.shaders, pipelines))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_ref().is_some_and(|s| Arc::ptr_eq(s, &self.0)) {
            ACTIVE.store(false, Ordering::Release);
            *current = None;
        }
    }
}

/// Device initialization recreates wgpu's private validation pipelines on every adapter.
/// Start the portable set at the boundary where application pipeline creation can begin.
pub(crate) fn device_ready(device: &RenderDevice) {
    if ACTIVE.load(Ordering::Acquire)
        && let Some(id) = device_identity(device)
    {
        with_log(id, |log| {
            log.engine_device = Some(device.device_id());
            log.pipelines.clear();
            log.error = None;
        });
    }
}

fn device_identity(device: &RenderDevice) -> Option<usize> {
    #[allow(unsafe_code)]
    fn address<A: hal::Api>(device: &wgpu::Device) -> Option<usize> {
        // SAFETY: the guard is used only to compare the device address while the wgpu device is alive.
        let guard = unsafe { device.as_hal::<A>() }?;
        Some(identity(&*guard))
    }
    match device.adapter.get_info().backend {
        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android", windows))]
        wgpu::Backend::Vulkan => address::<hal::api::Vulkan>(&device.device),
        #[cfg(windows)]
        wgpu::Backend::Dx12 => address::<hal::api::Dx12>(&device.device),
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        wgpu::Backend::Metal => address::<hal::api::Metal>(&device.device),
        _ => None,
    }
}

fn with_log(device: usize, f: impl FnOnce(&mut DeviceLog)) {
    let session = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(session) = session {
        f(session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(device)
            .or_default());
    }
}

fn encode_shader(
    desc: &hal::ShaderModuleDescriptor<'_>,
    input: &hal::ShaderInput<'_>,
) -> Result<Shader, String> {
    let checks = desc.runtime_checks;
    if !(checks.bounds_checks
        && checks.force_loop_bounding
        && checks.ray_query_initialization_tracking
        && checks.task_shader_dispatch_tracking
        && checks.mesh_shader_primitive_indices_clamp
        && checks.int_div_checks)
    {
        return Err("record requires a shader with disabled runtime checks".into());
    }
    let hal::ShaderInput::Naga(shader) = input else {
        return Err("native shader passthrough cannot be replayed portably".into());
    };
    if let Some(debug) = &shader.debug_source {
        // Vulkan embeds the source, label and source locations in debug SPIR-V.
        // Re-parsing the original WGSL reproduces all three in the installer.
        naga::front::wgsl::parse_str(&debug.source_code)
            .map_err(|e| format!("cannot capture debug shader {} as WGSL: {e}", debug.file_name))?;
        Ok(Shader::Wgsl {
            label: debug.file_name.to_string(),
            source: debug.source_code.to_string(),
        })
    } else {
        ron::ser::to_string(shader.module.as_ref())
            .map(Shader::Naga)
            .map_err(|e| e.to_string())
    }
}

impl DeviceLog {
    fn stage(&self, stage: &hal::ProgrammableStage<'_, dyn hal::DynShaderModule>) -> Result<Stage, String> {
        let shader = self
            .modules
            .get(&identity(stage.module))
            .ok_or("shader predates this capture")?
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(Stage {
            shader: shader.clone(),
            entry: stage.entry_point.into(),
            constants: stage.constants.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            zero_initialize: stage.zero_initialize_workgroup_memory,
        })
    }

    fn pipeline(
        &mut self,
        label: Option<&str>,
        layout: &dyn hal::DynPipelineLayout,
        kind: impl FnOnce(&Self) -> Result<PipelineKind, String>,
    ) {
        if self.engine_device.is_none() {
            return;
        }
        let build = || -> Result<_, String> {
            let layout = self
                .layouts
                .get(&identity(layout))
                .ok_or("pipeline layout predates this capture")?
                .clone()?;
            let pipeline = Pipeline {
                label: label.unwrap_or_default().into(),
                layout,
                kind: kind(self)?,
            };
            let bytes = serde_json::to_vec(&pipeline).map_err(|e| e.to_string())?;
            Ok((*blake3::hash(&bytes).as_bytes(), pipeline))
        };
        match build() {
            Ok((key, pipeline)) => {
                self.pipelines.entry(key).or_insert(pipeline);
            }
            Err(e) => {
                self.error
                    .get_or_insert_with(|| format!("{}: {e}", label.unwrap_or("pipeline")));
            }
        }
    }
}

impl Observer for Sink {
    fn active(&self) -> bool {
        ACTIVE.load(Ordering::Acquire)
    }

    fn group(&self, device: usize, id: usize, desc: &hal::BindGroupLayoutDescriptor<'_>) {
        with_log(device, |log| {
            log.groups.insert(id, desc.entries.to_vec());
        });
    }

    fn layout(
        &self,
        device: usize,
        id: usize,
        desc: &hal::PipelineLayoutDescriptor<'_, dyn hal::DynBindGroupLayout>,
    ) {
        with_log(device, |log| {
            let groups = desc
                .bind_group_layouts
                .iter()
                .map(|group| {
                    group
                        .map(|g| {
                            log.groups
                                .get(&identity(g))
                                .cloned()
                                .ok_or_else(|| "bind group layout predates this capture".to_string())
                        })
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>();
            log.layouts.insert(
                id,
                groups.map(|groups| Layout {
                    groups,
                    immediate_size: desc.immediate_size,
                }),
            );
        });
    }

    fn shader(
        &self,
        device: usize,
        desc: &hal::ShaderModuleDescriptor<'_>,
        input: &hal::ShaderInput<'_>,
    ) -> u64 {
        let token = TOKEN.fetch_add(1, Ordering::Relaxed);
        let shader = encode_shader(desc, input).map(|source| (source.digest(), source));
        with_log(device, |log| {
            let key = shader.map(|(key, source)| {
                log.shaders.entry(key.clone()).or_insert(source);
                key
            });
            log.pending_modules.insert(token, key);
        });
        token
    }

    fn module(&self, device: usize, id: usize, token: u64) {
        with_log(device, |log| {
            if let Some(shader) = log.pending_modules.remove(&token) {
                log.modules.insert(id, shader);
            }
        });
    }

    fn render(
        &self,
        device: usize,
        desc: &hal::RenderPipelineDescriptor<
            '_,
            dyn hal::DynPipelineLayout,
            dyn hal::DynShaderModule,
            dyn hal::DynPipelineCache,
        >,
    ) {
        with_log(device, |log| {
            log.pipeline(desc.label, desc.layout, |log| {
                let hal::VertexProcessor::Standard {
                    vertex_buffers,
                    vertex_stage,
                } = &desc.vertex_processor
                else {
                    return Err("mesh-shader pipeline is unsupported in this record version".into());
                };
                Ok(PipelineKind::Render(Box::new(RenderDescriptor {
                    vertex: log.stage(vertex_stage)?,
                    buffers: vertex_buffers
                        .iter()
                        .map(|v| {
                            v.as_ref().map(|v| Buffer {
                                stride: v.array_stride,
                                step: v.step_mode,
                                attributes: v.attributes.to_vec(),
                            })
                        })
                        .collect(),
                    fragment: desc.fragment_stage.as_ref().map(|s| log.stage(s)).transpose()?,
                    targets: desc.color_targets.to_vec(),
                    primitive: desc.primitive,
                    depth_stencil: desc.depth_stencil.clone(),
                    multisample: desc.multisample,
                    multiview_mask: desc.multiview_mask,
                })))
            })
        });
    }

    fn compute(
        &self,
        device: usize,
        desc: &hal::ComputePipelineDescriptor<
            '_,
            dyn hal::DynPipelineLayout,
            dyn hal::DynShaderModule,
            dyn hal::DynPipelineCache,
        >,
    ) {
        with_log(device, |log| {
            log.pipeline(desc.label, desc.layout, |log| {
                Ok(PipelineKind::Compute {
                    stage: log.stage(&desc.stage)?,
                })
            })
        });
    }

    fn unsupported(&self, device: usize, family: &'static str) {
        with_log(device, |log| {
            log.error
                .get_or_insert_with(|| format!("unsupported recorded {family}"));
        });
    }
}

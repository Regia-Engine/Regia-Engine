// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics sleep pass (spec 146 § 4 item 5, ADR-15690).
//
// Runs once after the last substep of a frame. Uses 4 storage buffers + 1 uniform buffer,
// f32 and u32 only, no 64-bit atomics, no subgroups, workgroup size 64.

struct SleepParams {
    body_count: u32,
    dt: f32,
    time_to_sleep: f32,
    world_enable_sleep: u32,
}

struct GpuSleep {
    threshold: f32,
    time: f32,
    wake_flags: u32,
    enable_sleep: u32,
    max_extent: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: SleepParams;
@group(0) @binding(1) var<storage, read> linear_velocities: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> angular_velocities: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> flags: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read_write> sleep_buf: array<GpuSleep>;

@compute @workgroup_size(64)
fn sleep_pass(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if i >= params.body_count {
        return;
    }

    var f = flags[i];
    if f.x != 0u {
        return;
    }

    // `let`: a `var` of a buffer's struct type carries an explicit layout Vulkan forbids in Function
    // storage (VUID-StandaloneSpirv-None-10684, ADR-026). The pass stores the members it changes.
    let s = sleep_buf[i];
    if s.wake_flags != 0u || (f.z & 6u) != 0u {
        f.z = 0u;
        sleep_buf[i].time = 0.0;
        sleep_buf[i].wake_flags = 0u;
        flags[i] = f;
        return;
    }

    if params.world_enable_sleep == 0u || s.enable_sleep == 0u {
        f.z = 0u;
        sleep_buf[i].time = 0.0;
        flags[i] = f;
        return;
    }

    if (f.z & 1u) != 0u {
        return;
    }

    let v = linear_velocities[i].xyz;
    let w = abs(angular_velocities[i].xyz);
    let e = s.max_extent.xyz;
    let arc = vec3<f32>(
        w.y * e.z + w.z * e.y,
        w.z * e.x + w.x * e.z,
        w.x * e.y + w.y * e.x,
    );
    let v_len = sqrt(v.x * v.x + v.y * v.y + v.z * v.z);
    let arc_len = sqrt(arc.x * arc.x + arc.y * arc.y + arc.z * arc.z);
    let speed = v_len + arc_len;

    var time = 0.0;
    if speed > s.threshold {
        f.z = 0u;
    } else {
        time = s.time + params.dt;
        if time >= params.time_to_sleep {
            f.z = 1u;
        } else {
            f.z = 0u;
        }
    }

    sleep_buf[i].time = time;
    flags[i] = f;
}

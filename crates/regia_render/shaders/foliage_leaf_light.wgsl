// SPDX-License-Identifier: ISC
// Portions ported from botanic-gen (https://github.com/Zicore/botanic-gen, commit edf3a8b90a440ac90e0e0e849b318ccdc5a0167d).
// Copyright (c) Zicore
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
//
// Helpers for the opt-in leaf surface. The default vertex stage does not call
// botanica_puff, so a shadow pass does not shear cards. Default puff when leaf
// light is on: 0.45. Transmission is added as emissive at 0.35 of the through
// term, because the surface cannot scale the sun itself.

fn botanica_foliage_light(nol: f32, through: f32, vol: f32) -> vec2<f32> {
    let sun = mix(0.25, 1.0, clamp((nol + 0.35) / 1.35, 0.0, 1.0));
    let sun_through = mix(0.45, 1.0, clamp((nol + 0.7) / 1.7, 0.0, 1.0));
    let toward = clamp(-vol, 0.0, 1.0);
    return vec2<f32>(sun * (1.0 - through), sun_through * through * (0.6 + 1.4 * toward * toward));
}

fn botanica_through(face: vec3<f32>, light: vec3<f32>) -> f32 {
    return 1.0 - smoothstep(-0.15, 0.15, dot(face, light));
}

fn botanica_puff(dp: vec3<f32>, n0: vec3<f32>, view: vec3<f32>, puff: f32) -> vec3<f32> {
    let c = dot(n0, view);
    let k = puff * 0.8 * (1.0 - abs(c)) * clamp(c * 5.0, -1.0, 1.0);
    let sheared = dp - n0 * (dot(dp, view) * k);
    return sheared * inverseSqrt(1.0 + 0.5 * k * k * (1.0 - c * c));
}

fn botanica_puff_k(n0: vec3<f32>, view: vec3<f32>, puff: f32) -> f32 {
    let c = dot(n0, view);
    return puff * 0.8 * (1.0 - abs(c)) * clamp(c * 5.0, -1.0, 1.0);
}

fn botanica_transmission_tint(pigment: vec3<f32>) -> vec3<f32> {
    return mix(vec3<f32>(1.0), sqrt(max(pigment, vec3<f32>(0.0))), 0.8) * 2.4;
}

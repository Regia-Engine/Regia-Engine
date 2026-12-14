// SPDX-License-Identifier: MPL-2.0
//! Renderer-facing web material cook contract (spec 141 § 3, ADR-11410).
//!
//! The web cook asks this module, per material and per selected browser tier, which bounded
//! variant draws it. Every semantic the material declares **essential** must be preserved,
//! either directly by the variant's shader or by a baked/CPU transformation that keeps its
//! meaning (a 120-joint skin split into palettes of [`MAX_LOW_JOINTS`], morph targets blended on
//! the CPU, a virtual texture cooked to resident mips). An optional semantic may be
//! approximated (transmission drawn as alpha-blended tint without refraction, parallax as normal
//! map only) or dropped (`dropped (optional)` for semantics the Low shader does not implement,
//! such as clearcoat, sheen, anisotropy, subsurface or iridescence), and the handling is recorded.
//! An essential semantic the tier cannot preserve fails the cook with the asset id and reason: the
//! renderer never substitutes an arbitrary default material.
//!
//! The asset-variant format and the cook itself belong to the assets/package lanes; this is the
//! decision function and its records, which they call and store.

use serde::Serialize;

use super::MAX_LOW_JOINTS;
use super::plan::{PassFallback, WebPass, WebRenderPlan, WebTier};

/// A shading or geometry semantic a material relies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case", tag = "semantic")]
pub enum MaterialSemantic {
    /// Base color (texture and/or factor).
    BaseColor,
    /// Tangent-space normal map.
    NormalMap,
    /// Metallic/roughness.
    MetallicRoughness,
    /// Emissive color.
    Emissive,
    /// Ambient occlusion map.
    Occlusion,
    /// Alpha-tested cutout.
    AlphaMask,
    /// Alpha-blended transparency.
    AlphaBlend,
    /// Baked lightmap UVs/texture.
    Lightmapped,
    /// Skinned to `joints` joints.
    Skinned {
        /// Joint count of the mesh.
        joints: u32,
    },
    /// Blend shapes.
    MorphTargets {
        /// Target count.
        targets: u32,
    },
    /// A clear-coat layer.
    Clearcoat,
    /// Cloth sheen.
    Sheen,
    /// Anisotropic specular.
    Anisotropy,
    /// Thin-film iridescence.
    Iridescence,
    /// Refraction through the surface (needs a scene-color copy).
    Transmission,
    /// Subsurface scattering.
    Subsurface,
    /// Parallax/height mapping.
    Parallax,
    /// A water surface.
    Water,
    /// Textures streamed through virtual texture pages.
    VirtualTexture,
    /// Shading reads data a GPU pass writes into storage buffers (GPU simulation output).
    StorageDriven,
}

impl MaterialSemantic {
    /// Stable name for reports and cook errors.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::BaseColor => "base_color",
            Self::NormalMap => "normal_map",
            Self::MetallicRoughness => "metallic_roughness",
            Self::Emissive => "emissive",
            Self::Occlusion => "occlusion",
            Self::AlphaMask => "alpha_mask",
            Self::AlphaBlend => "alpha_blend",
            Self::Lightmapped => "lightmapped",
            Self::Skinned { .. } => "skinned",
            Self::MorphTargets { .. } => "morph_targets",
            Self::Clearcoat => "clearcoat",
            Self::Sheen => "sheen",
            Self::Anisotropy => "anisotropy",
            Self::Iridescence => "iridescence",
            Self::Transmission => "transmission",
            Self::Subsurface => "subsurface",
            Self::Parallax => "parallax",
            Self::Water => "water",
            Self::VirtualTexture => "virtual_texture",
            Self::StorageDriven => "storage_driven",
        }
    }
}

/// Whether the game needs a semantic to be faithful.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticNeed {
    /// Must be preserved (directly or by a meaning-preserving bake) or the cook fails.
    Essential,
    /// May be approximated or dropped on a weaker tier; the change is recorded.
    Optional,
}

/// What a material declares to the web cook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebMaterialNeeds {
    /// The material's asset id (printed in every refusal).
    pub asset_id: String,
    /// Its semantics and how much each matters.
    pub semantics: Vec<(MaterialSemantic, SemanticNeed)>,
}

/// How the variant handles one semantic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SemanticTreatment {
    /// The semantic.
    pub semantic: MaterialSemantic,
    /// `preserved`, `baked` (a meaning-preserving cook or CPU transformation) or
    /// `approximated` (optional semantics only).
    pub treatment: &'static str,
    /// What was done (for `baked` and `approximated`).
    pub how: &'static str,
}

/// The bounded web variant of one material.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebMaterialVariant {
    /// The material's asset id.
    pub asset_id: String,
    /// The tier it was cooked for.
    pub tier: WebTier,
    /// Shader entry points that draw it (`file:entry` on Low, `engine:<pass>` on WebGPU tiers).
    pub shader_entries: Vec<String>,
    /// Per-semantic treatment, in declaration order.
    pub treatments: Vec<SemanticTreatment>,
    /// Joint palettes a split skinned mesh needs on Low (`ceil(joints / MAX_LOW_JOINTS)`), else 1.
    pub skin_palettes: u32,
}

impl WebMaterialVariant {
    /// The treatment of `semantic` (matched by name, so `Skinned { .. }` finds any joint count).
    #[must_use]
    pub fn treatment(&self, semantic: &str) -> Option<&SemanticTreatment> {
        self.treatments.iter().find(|t| t.semantic.name() == semantic)
    }
}

/// The web cook cannot produce a faithful variant. `code` is `web_material_unsupported`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{code}: material {asset_id} cannot be cooked for the {tier} web tier: {}", .problems.join("; "))]
pub struct WebCookRefusal {
    /// Always `web_material_unsupported` (agent protocol).
    pub code: &'static str,
    /// The material's asset id.
    pub asset_id: String,
    /// The tier name.
    pub tier: &'static str,
    /// One line per essential semantic that cannot be preserved: `<semantic>: <reason>`.
    pub problems: Vec<String>,
}

/// Outcome of one semantic before need is applied.
enum Handling {
    Preserved,
    Baked(&'static str),
    /// Can be approximated when optional; refused with the reason when essential.
    Approximate(&'static str, &'static str),
    /// Cannot be represented at all on this tier; dropped when optional.
    Unsupported(&'static str),
}

fn handling(semantic: MaterialSemantic, plan: &WebRenderPlan) -> Handling {
    use MaterialSemantic as S;
    let low = plan.tier == WebTier::Low;
    let off = |pass: WebPass| !plan.runs(pass);
    match semantic {
        S::BaseColor
        | S::NormalMap
        | S::MetallicRoughness
        | S::Emissive
        | S::Occlusion
        | S::AlphaMask
        | S::Lightmapped => Handling::Preserved,
        S::AlphaBlend => {
            if off(WebPass::OrderIndependentTransparency) {
                Handling::Baked("drawn with the sorted-transparency variant (CPU back-to-front order)")
            } else {
                Handling::Preserved
            }
        }
        S::Skinned { joints } => {
            if !off(WebPass::ComputeSkinning) {
                Handling::Preserved
            } else if joints <= MAX_LOW_JOINTS {
                Handling::Baked("uniform joint palette (vs_skinned)")
            } else {
                Handling::Baked(
                    "mesh split at cook into joint palettes of at most 64, each drawn with vs_skinned",
                )
            }
        }
        S::MorphTargets { .. } => {
            if off(WebPass::GpuMorphTargets) {
                Handling::Baked("targets blended on the CPU into a dynamic vertex buffer")
            } else {
                Handling::Preserved
            }
        }
        S::VirtualTexture => {
            if off(WebPass::VirtualTexturePaging) {
                Handling::Baked("cooked to resident mip chains within the tier residency budget")
            } else {
                Handling::Preserved
            }
        }
        S::Water => {
            if off(WebPass::WaterSimulation) {
                // The surface still reads as water and keeps its collision/buoyancy data, which
                // gameplay owns; only the simulated wave shape becomes animated normal maps.
                Handling::Baked("forward water material (animated normals, Fresnel, depth tint)")
            } else {
                Handling::Preserved
            }
        }
        S::StorageDriven => {
            if low {
                Handling::Unsupported("reads GPU-written storage buffers, which WebGL2 does not have")
            } else {
                Handling::Preserved
            }
        }
        S::Clearcoat if low => Handling::Unsupported("the Low forward shader has a single specular lobe"),
        S::Sheen if low => Handling::Unsupported("the Low forward shader has no sheen lobe"),
        S::Anisotropy if low => Handling::Unsupported("the Low forward shader is isotropic"),
        S::Parallax if low => Handling::Approximate(
            "normal map only",
            "the Low forward shader does no height-field marching",
        ),
        S::Subsurface if low => Handling::Unsupported("the Low forward shader has no subsurface profile"),
        S::Iridescence if low => Handling::Unsupported("the Low forward shader has no thin-film term"),
        S::Transmission if low => Handling::Approximate(
            "alpha-blended tint without refraction",
            "the Low tier has no scene-color copy to refract",
        ),
        S::Clearcoat
        | S::Sheen
        | S::Anisotropy
        | S::Parallax
        | S::Subsurface
        | S::Iridescence
        | S::Transmission => Handling::Preserved,
    }
}

/// Cook the web variant of one material for a selected plan.
///
/// # Errors
///
/// [`WebCookRefusal`] (`web_material_unsupported`) listing every essential semantic the tier
/// cannot preserve, with the asset id. Optional semantics never cause a refusal.
pub fn cook_web_material(
    needs: &WebMaterialNeeds,
    plan: &WebRenderPlan,
) -> Result<WebMaterialVariant, WebCookRefusal> {
    let mut treatments = Vec::new();
    let mut problems = Vec::new();
    for &(semantic, need) in &needs.semantics {
        match (handling(semantic, plan), need) {
            (Handling::Preserved, _) => treatments.push(SemanticTreatment {
                semantic,
                treatment: "preserved",
                how: "",
            }),
            (Handling::Baked(how), _) => treatments.push(SemanticTreatment {
                semantic,
                treatment: "baked",
                how,
            }),
            (Handling::Approximate(how, _), SemanticNeed::Optional) => treatments.push(SemanticTreatment {
                semantic,
                treatment: "approximated",
                how,
            }),
            (Handling::Unsupported(_), SemanticNeed::Optional) => treatments.push(SemanticTreatment {
                semantic,
                treatment: "approximated",
                how: "dropped (optional)",
            }),
            (Handling::Approximate(_, why) | Handling::Unsupported(why), SemanticNeed::Essential) => {
                problems.push(format!("{} (essential): {why}", semantic.name()));
            }
        }
    }
    if !problems.is_empty() {
        return Err(WebCookRefusal {
            code: "web_material_unsupported",
            asset_id: needs.asset_id.clone(),
            tier: plan.tier.name(),
            problems,
        });
    }
    let has = |name: &str| needs.semantics.iter().any(|(s, _)| s.name() == name);
    let joints = needs
        .semantics
        .iter()
        .find_map(|(s, _)| match s {
            MaterialSemantic::Skinned { joints } => Some(*joints),
            _ => None,
        })
        .unwrap_or(0);
    let palette_skinning = joints > 0 && !plan.runs(WebPass::ComputeSkinning);
    let skin_palettes = if palette_skinning {
        joints.div_ceil(MAX_LOW_JOINTS).max(1)
    } else {
        1
    };
    let mut shader_entries = Vec::new();
    if plan.tier == WebTier::Low {
        let vs = if palette_skinning {
            "vs_skinned"
        } else {
            "vs_static"
        };
        let fs = if has("water") {
            "fs_water"
        } else if has("alpha_blend") || has("transmission") {
            "fs_transparent"
        } else if has("alpha_mask") {
            "fs_masked"
        } else {
            "fs_opaque"
        };
        shader_entries.push(format!("web_low_forward.wgsl:{vs}"));
        shader_entries.push(format!("web_low_forward.wgsl:{fs}"));
    } else {
        shader_entries.push(format!("engine:{}", WebPass::ForwardRaster.name()));
        if palette_skinning {
            for entry in PassFallback::UniformPaletteSkinning.shader_entries() {
                shader_entries.push((*entry).to_string());
            }
        }
        if has("water") && !plan.runs(WebPass::WaterSimulation) {
            for entry in PassFallback::ForwardWaterMaterial.shader_entries() {
                shader_entries.push((*entry).to_string());
            }
        }
    }
    Ok(WebMaterialVariant {
        asset_id: needs.asset_id.clone(),
        tier: plan.tier,
        shader_entries,
        treatments,
        skin_palettes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_game::{WebCapabilities, WebRenderRequest, low_entry_exists, select_web_plan};

    fn low() -> WebRenderPlan {
        select_web_plan(
            WebRenderRequest::forced_webgl2(),
            &WebCapabilities::webgl2_floor(),
        )
        .expect("low")
    }

    fn standard() -> WebRenderPlan {
        select_web_plan(WebRenderRequest::default(), &WebCapabilities::webgpu_baseline()).expect("standard")
    }

    fn needs(id: &str, semantics: &[(MaterialSemantic, SemanticNeed)]) -> WebMaterialNeeds {
        WebMaterialNeeds {
            asset_id: id.to_string(),
            semantics: semantics.to_vec(),
        }
    }

    /// `web_material_variant_refusal`: an essential semantic the tier cannot preserve fails the
    /// cook by asset id; supported baked variants keep every essential semantic.
    #[test]
    fn web_material_variant_refusal() {
        use MaterialSemantic as S;
        use SemanticNeed::{Essential, Optional};
        let plan = low();
        // Refused: essential GPU-driven shading and essential refraction, both named.
        let err = cook_web_material(
            &needs(
                "mat/lens_puzzle_glass",
                &[
                    (S::BaseColor, Essential),
                    (S::Transmission, Essential),
                    (S::StorageDriven, Essential),
                ],
            ),
            &plan,
        )
        .expect_err("refused");
        assert_eq!(err.code, "web_material_unsupported");
        assert_eq!(err.asset_id, "mat/lens_puzzle_glass");
        assert_eq!(err.problems.len(), 2, "{:?}", err.problems);
        let text = err.to_string();
        assert!(
            text.contains("mat/lens_puzzle_glass")
                && text.contains("transmission")
                && text.contains("storage_driven")
        );
        assert!(text.contains("low"));
        // The same material with refraction optional still fails on the essential storage read.
        let err = cook_web_material(
            &needs(
                "mat/x",
                &[(S::Transmission, Optional), (S::StorageDriven, Essential)],
            ),
            &plan,
        )
        .expect_err("still refused");
        assert_eq!(err.problems.len(), 1);
        // Supported: a 120-joint skinned character with morphs, a masked foliage card, water.
        let cases = [
            (
                "mat/hero",
                vec![
                    (S::BaseColor, Essential),
                    (S::NormalMap, Essential),
                    (S::Skinned { joints: 120 }, Essential),
                    (S::MorphTargets { targets: 12 }, Essential),
                    (S::Clearcoat, Optional),
                ],
            ),
            (
                "mat/fern",
                vec![(S::BaseColor, Essential), (S::AlphaMask, Essential)],
            ),
            (
                "mat/lake",
                vec![(S::Water, Essential), (S::Lightmapped, Essential)],
            ),
            (
                "mat/terrain",
                vec![(S::VirtualTexture, Essential), (S::BaseColor, Essential)],
            ),
        ];
        for (id, semantics) in cases {
            let variant = cook_web_material(&needs(id, &semantics), &plan).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(variant.asset_id, id);
            for (semantic, need) in &semantics {
                let t = variant.treatment(semantic.name()).expect("treated");
                if *need == Essential {
                    assert!(
                        matches!(t.treatment, "preserved" | "baked"),
                        "{id}: essential {} was {}",
                        semantic.name(),
                        t.treatment
                    );
                }
            }
            for entry in &variant.shader_entries {
                assert!(low_entry_exists(entry), "{id}: {entry} is not a gated Low entry");
            }
        }
        let hero = cook_web_material(
            &needs("mat/hero", &[(S::Skinned { joints: 120 }, Essential)]),
            &plan,
        )
        .expect("hero");
        assert_eq!(hero.skin_palettes, 2);
        assert!(
            hero.shader_entries
                .contains(&"web_low_forward.wgsl:vs_skinned".to_string())
        );
        let clear = cook_web_material(&needs("mat/car", &[(S::Clearcoat, Optional)]), &plan).expect("car");
        assert_eq!(
            clear.treatment("clearcoat").map(|t| t.treatment),
            Some("approximated")
        );
        let lake = cook_web_material(&needs("mat/lake", &[(S::Water, Essential)]), &plan).expect("lake");
        assert_eq!(lake.shader_entries[1], "web_low_forward.wgsl:fs_water");
    }

    #[test]
    fn webgpu_standard_preserves_what_low_refuses() {
        use MaterialSemantic as S;
        let m = needs(
            "mat/gpu_sim_surface",
            &[
                (S::StorageDriven, SemanticNeed::Essential),
                (S::Clearcoat, SemanticNeed::Essential),
            ],
        );
        assert!(cook_web_material(&m, &low()).is_err());
        let v = cook_web_material(&m, &standard()).expect("standard keeps both");
        assert!(v.treatments.iter().all(|t| t.treatment == "preserved"));
        assert_eq!(v.shader_entries, vec!["engine:forward_raster".to_string()]);
    }

    #[test]
    fn optional_unimplemented_low_semantics_are_recorded_as_dropped() {
        use MaterialSemantic as S;
        use SemanticNeed::{Essential, Optional};
        let plan = low();
        let variant = cook_web_material(
            &needs(
                "mat/optional_pbr",
                &[
                    (S::Clearcoat, Optional),
                    (S::Sheen, Optional),
                    (S::Anisotropy, Optional),
                    (S::Subsurface, Optional),
                    (S::Iridescence, Optional),
                    (S::Parallax, Optional),
                    (S::Transmission, Optional),
                ],
            ),
            &plan,
        )
        .expect("optional semantics cook on Low");
        for dropped in ["clearcoat", "sheen", "anisotropy", "subsurface", "iridescence"] {
            let t = variant.treatment(dropped).expect(dropped);
            assert_eq!(t.treatment, "approximated", "{dropped}");
            assert_eq!(
                t.how, "dropped (optional)",
                "{dropped} must be recorded as dropped because lighting does not implement it"
            );
        }
        assert_eq!(
            variant.treatment("parallax").map(|t| t.how),
            Some("normal map only")
        );
        assert_eq!(
            variant.treatment("transmission").map(|t| t.how),
            Some("alpha-blended tint without refraction")
        );
        for essential in [S::Clearcoat, S::Sheen, S::Anisotropy, S::Subsurface] {
            let err = cook_web_material(&needs("mat/req", &[(essential, Essential)]), &plan)
                .expect_err("essential unimplemented semantic must still be refused");
            assert_eq!(err.code, "web_material_unsupported");
        }
    }
}

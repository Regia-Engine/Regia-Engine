// SPDX-License-Identifier: MPL-2.0
//! The Rust and WGSL struct ratchet over every engine crate's shaders, and the binding-limits
//! report (ADR-3002). The checker lives in `regia_render::shader_contract`; this module gathers the
//! shader sources of the other crates, their registry rows and the allowlist.

use regia_render::{AllowEntry, ContractReport, ContractRow, LimitsReport, MatrixScope};

/// Every row: `regia_render`, `regia_terrain`, `regia_vfx`, `regia_pt`, `regia_phys_gpu`, the mesh map baker, the
/// texture packer and `regia_physics`.
#[must_use]
pub fn rows() -> Vec<ContractRow> {
    let mut rows = regia_render::render_contract_rows();
    rows.extend(regia_2d::shader_contract_rows());
    rows.extend(regia_terrain::shader_contract_rows());
    rows.extend(regia_vfx::shader_contract_rows());
    rows.extend(regia_pt::shader_contract_rows());
    rows.extend(phys_gpu_rows());
    rows.extend(regia_asset_pipeline::mesh_map_bake::shader_contract_rows());
    rows.extend(regia_asset_pipeline::texture_gpu::shader_contract_rows());
    rows.extend(physics_cloth_learned_contract_rows());
    rows.extend(physics_cloth_learned_net_contract_rows());
    rows
}

/// Rows of the GPU physics passes (ADR-15690). They stand here because `regia_phys_gpu` links
/// `regia_render`, which owns the row type, only behind its `experimental_gpu_physics` feature,
/// while its host structs compile in every build.
fn phys_gpu_rows() -> Vec<ContractRow> {
    use regia_phys_gpu::uniforms::{
        BroadphaseUniform, IntegrateUniform, NarrowSolveUniform, ObstacleUploadParams, PackBodiesParams,
        PassValueUniform, QueryParams, SleepUniform, SortUniform,
    };
    use regia_phys_gpu::{
        GpuAabb, GpuContactManifold, GpuDynamics, GpuImpulseRecord, GpuObstacleUpload, GpuOverlapQuery,
        GpuQueryBody, GpuRayHit, GpuRayQuery, GpuShapeCastQuery, GpuSleep, GpuStaticBvhNode, GpuStaticPrim,
        GpuStaticProxy,
    };
    use regia_render::contract_row;

    const STATIC_TREE: &str = "broadphase_static.wgsl,query_rays_static.wgsl,query_shape_cast_static.wgsl";

    vec![
        contract_row!(
            "broadphase_morton.wgsl,broadphase_static.wgsl,broadphase_traverse.wgsl,broadphase_tree.wgsl,\
             coupling_upload.wgsl,pack_bodies.wgsl,query_overlap.wgsl,query_rays.wgsl,query_shape_cast.wgsl",
            "AabbGpu",
            GpuAabb { lo => min, hi => max }
        ),
        contract_row!(
            "broadphase_tree.wgsl",
            "BroadphaseParams",
            BroadphaseUniform {
                n,
                max_pairs,
                count_index,
                n_internal,
                max_static_pairs,
                static_node_count,
                refit_par_rounds,
                refit_end_round,
                scene_min,
                scene_max,
            }
        ),
        // Only the tree passes read the refit rounds; the other passes name the two words padding.
        contract_row!(
            "broadphase_morton.wgsl,broadphase_static.wgsl,broadphase_traverse.wgsl",
            "BroadphaseParams",
            BroadphaseUniform {
                n, max_pairs, count_index, n_internal, max_static_pairs, static_node_count,
                _pad0 => refit_par_rounds, _pad1 => refit_end_round, scene_min, scene_max,
            }
        ),
        contract_row!(
            "broadphase_sort.wgsl",
            "SortUniform",
            SortUniform {
                n,
                num_tg,
                blocks_per_tg,
                extra_tg
            }
        ),
        contract_row!(
            "broadphase_sort.wgsl",
            "PassShiftUniform",
            PassValueUniform { shift => value, _pad0, _pad1, _pad2 }
        ),
        contract_row!(
            "broadphase_tree.wgsl",
            "RefitPassParams",
            PassValueUniform { round => value, _pad0, _pad1, _pad2 }
        ),
        contract_row!(
            "color_work.wgsl,narrow_prepare.wgsl,post_solve.wgsl,solve_color.wgsl,solve_jacobi.wgsl",
            "PassIndexUniform",
            PassValueUniform {
                value,
                _pad0,
                _pad1,
                _pad2
            }
        ),
        // `min` and `max` are arrays in Rust and three scalars in WGSL; `offset_of!` names an array's
        // first element only.
        contract_row!(
            STATIC_TREE,
            "StaticBvhNode",
            GpuStaticBvhNode { min_x => min, packed, max_x => max, proxy_offset }
        )
        .partial(),
        contract_row!(
            STATIC_TREE,
            "StaticProxy",
            GpuStaticProxy {
                min_x => min, body_id, max_x => max, primitive_id, body_generation, proxy_kind,
                material_index, edge_flags,
            }
        )
        .partial(),
        contract_row!(
            "coupling_upload.wgsl",
            "ObstacleUploadParams",
            ObstacleUploadParams {
                upload_count,
                body_count,
                _pad0,
                _pad1
            }
        ),
        contract_row!(
            "coupling_upload.wgsl",
            "GpuObstacleUpload",
            GpuObstacleUpload {
                pos_slot,
                orientation,
                linear_velocity,
                angular_velocity,
                aabb_min,
                aabb_max,
            }
        ),
        contract_row!(
            "integrate.wgsl",
            "IntegrateParams",
            IntegrateUniform {
                body_count,
                h,
                inv_dt,
                max_linear_speed,
                gravity
            }
        ),
        contract_row!(
            "integrate.wgsl,post_solve.wgsl",
            "GpuDynamics",
            GpuDynamics {
                force_gravity_scale,
                torque_linear_damping,
                angular_damping_extra
            }
        ),
        contract_row!(
            "sleep.wgsl",
            "SleepParams",
            SleepUniform {
                body_count,
                dt,
                time_to_sleep,
                world_enable_sleep
            }
        ),
        contract_row!(
            "sleep.wgsl",
            "GpuSleep",
            GpuSleep {
                threshold,
                time,
                wake_flags,
                enable_sleep,
                max_extent
            }
        ),
        contract_row!(
            "color_ctrl.wgsl,color_work.wgsl,emit_impulses.wgsl,init_manifolds.wgsl,narrow_convex.wgsl,\
             narrow_dyn.wgsl,narrow_filter_static_convex.wgsl,narrow_prepare.wgsl,narrow_static.wgsl,\
             narrow_static_convex.wgsl,post_solve.wgsl,snapshot_vel.wgsl,solve_color.wgsl,solve_jacobi.wgsl,\
             solve_jacobi_apply.wgsl",
            "NarrowSolveUniform",
            NarrowSolveUniform {
                body_count,
                max_manifolds,
                max_impulses,
                max_gs_colors,
                h,
                inv_h,
                compliance,
                friction,
                post_integrate,
                frame_dt,
                frame_lo,
                frame_hi,
                max_dyn_pairs,
                max_static_pairs,
                static_node_count,
                _pad0,
            }
        ),
        // `points` is an array in Rust and `p0` to `p3` in WGSL.
        contract_row!(
            "emit_impulses.wgsl,init_manifolds.wgsl,narrow_convex.wgsl,narrow_dyn.wgsl,narrow_static.wgsl,\
             narrow_static_convex.wgsl,solve_color.wgsl,solve_jacobi.wgsl",
            "GpuContactManifold",
            GpuContactManifold {
                body_a, body_b, point_count, flags, normal_compliance, p0 => points, lambdas, biases,
            }
        )
        .partial(),
        contract_row!(
            "emit_impulses.wgsl",
            "GpuImpulseRecord",
            GpuImpulseRecord {
                impulse,
                point,
                cpu_body,
                generation,
                frame_lo,
                frame_hi
            }
        ),
        contract_row!(
            "narrow_static.wgsl,narrow_static_convex.wgsl",
            "GpuStaticPrim",
            GpuStaticPrim { p0, p1, p2 }
        ),
        contract_row!(
            "query_rays_static.wgsl,query_shape_cast_static.wgsl",
            "StaticPrim",
            GpuStaticPrim { p0, p1, p2 }
        ),
        contract_row!(
            "pack_bodies.wgsl",
            "PackBodiesParams",
            PackBodiesParams {
                body_count,
                _pad0,
                _pad1,
                _pad2
            }
        ),
        contract_row!(
            "pack_bodies.wgsl,query_overlap.wgsl,query_rays.wgsl,query_shape_cast.wgsl",
            "GpuQueryBody",
            GpuQueryBody {
                pos_kind,
                orientation,
                shape,
                aabb_min_mask,
                aabb_max_type
            }
        ),
        contract_row!(
            "query_overlap.wgsl,query_rays.wgsl,query_rays_static.wgsl,query_shape_cast.wgsl,\
             query_shape_cast_static.wgsl",
            "QueryParams",
            QueryParams {
                query_count,
                body_count,
                n_internal,
                static_node_count,
                out_header_words,
                out_total_words,
                _pad0,
                _pad1,
            }
        ),
        contract_row!(
            "query_rays.wgsl,query_rays_static.wgsl",
            "GpuRayQuery",
            GpuRayQuery {
                origin_max_dist,
                dir_mask
            }
        ),
        contract_row!(
            "query_rays.wgsl,query_rays_static.wgsl,query_shape_cast.wgsl,query_shape_cast_static.wgsl",
            "GpuRayHit",
            GpuRayHit {
                normal_fraction,
                hit_slot_source
            }
        ),
        contract_row!(
            "query_shape_cast.wgsl,query_shape_cast_static.wgsl",
            "GpuShapeCastQuery",
            GpuShapeCastQuery {
                pos_kind,
                orientation,
                shape,
                disp_mask
            }
        ),
        contract_row!(
            "query_overlap.wgsl",
            "GpuOverlapQuery",
            GpuOverlapQuery { min_or_center_kind, max_or_radius_mask, slice_meta => meta }
        ),
    ]
}

/// Rows of the learned cloth network and solver-loop shaders (`net-*.wgsl`).
fn physics_cloth_learned_net_contract_rows() -> Vec<ContractRow> {
    use regia_physics::cloth::learned::guard::GpuGuardTriangle;
    use regia_physics::cloth::learned::net::{GpuNetHistory, GpuNetParams};
    use regia_physics::cloth::learned::solver::{GpuNetAnchors, GpuNetConstraint, GpuNetStepOut};
    use regia_physics::cloth::learned::{GpuVertexKinematics, GpuVertexStatic};
    vec![
        regia_render::contract_row!(
            "net-rms.wgsl,net-encode.wgsl,net-block.wgsl,net-scale.wgsl,net-begin.wgsl,net-step.wgsl,net-accept.wgsl,net-finish.wgsl",
            "NetParams",
            GpuNetParams {
                counts,
                scalars0,
                scalars1,
                scalars2,
                log_scale_init,
            }
        ),
        regia_render::contract_row!(
            "net-rms.wgsl,net-encode.wgsl,net-begin.wgsl,net-step.wgsl,net-finish.wgsl",
            "VertexStatic",
            GpuVertexStatic { phys, flags_layer }
        ),
        regia_render::contract_row!(
            "net-begin.wgsl,net-step.wgsl,net-finish.wgsl",
            "VertexKinematics",
            GpuVertexKinematics {
                x_inertial,
                pose_target,
                f_wind,
            }
        ),
        regia_render::contract_row!(
            "net-encode.wgsl,net-begin.wgsl,net-accept.wgsl",
            "NetHistory",
            GpuNetHistory {
                prev_grad,
                prev_update
            }
        ),
        regia_render::contract_row!(
            "net-begin.wgsl,net-step.wgsl,net-accept.wgsl,net-finish.wgsl",
            "NetAnchors",
            GpuNetAnchors { x_start, x_ref }
        ),
        regia_render::contract_row!(
            "net-step.wgsl,net-accept.wgsl",
            "NetStepOut",
            GpuNetStepOut { x_next, update }
        ),
        regia_render::contract_row!(
            "net-step.wgsl",
            "NetConstraint",
            GpuNetConstraint {
                reach_standoff,
                normal
            }
        ),
        regia_render::contract_row!(
            "net-finish.wgsl",
            "GuardTriangle",
            GpuGuardTriangle { indices, rest }
        ),
    ]
}

fn physics_cloth_learned_contract_rows() -> Vec<ContractRow> {
    use regia_physics::cloth::learned::contact::{GpuBodyProxy, GpuContactParams, GpuPairParams};
    use regia_physics::cloth::learned::dat::GpuDatParams;
    use regia_physics::cloth::learned::lbvh::{GpuLbvhNode, GpuLbvhParams};
    use regia_physics::cloth::learned::{
        GpuEnergyParams, GpuHinge, GpuStitch, GpuTet, GpuTriangle, GpuVertexKinematics, GpuVertexStatic,
    };
    vec![
        regia_render::contract_row!(
            "energy-clear.wgsl,energy-nodal.wgsl,energy-stretch.wgsl,energy-bend.wgsl,energy-stitch.wgsl,energy-tet.wgsl,energy-resolve.wgsl",
            "EnergyParams",
            GpuEnergyParams {
                counts0,
                counts1,
                gravity_inv_dt_sq,
                scalar_params,
            }
        ),
        regia_render::contract_row!(
            "energy-nodal.wgsl,energy-resolve.wgsl",
            "VertexStatic",
            GpuVertexStatic { phys, flags_layer }
        ),
        regia_render::contract_row!(
            "energy-nodal.wgsl",
            "VertexKinematics",
            GpuVertexKinematics {
                x_inertial,
                pose_target,
                f_wind,
            }
        ),
        regia_render::contract_row!(
            "energy-stretch.wgsl",
            "TriangleElem",
            GpuTriangle { indices, dm_inv, mat }
        ),
        regia_render::contract_row!("energy-bend.wgsl", "HingeElem", GpuHinge { indices, params }),
        regia_render::contract_row!("energy-stitch.wgsl", "StitchElem", GpuStitch { indices, params }),
        regia_render::contract_row!(
            "energy-tet.wgsl",
            "TetElem",
            GpuTet {
                indices,
                dm_col0_vol,
                dm_col1_mu,
                dm_col2_lambda,
            }
        ),
        regia_render::contract_row!(
            "lbvh-bounds.wgsl,lbvh-morton.wgsl,lbvh-sort.wgsl,lbvh-tree.wgsl,lbvh-refit.wgsl",
            "LbvhParams",
            GpuLbvhParams {
                counts,
                bases,
                bounds_params,
            }
        ),
        regia_render::contract_row!(
            "lbvh-tree.wgsl,contact-pairs.wgsl",
            "LbvhNode",
            GpuLbvhNode {
                aabb_min,
                left,
                aabb_max,
                right,
            }
        ),
        regia_render::contract_row!(
            "contact-pairs.wgsl,contact-prefix.wgsl",
            "PairParams",
            GpuPairParams { counts, bases, radii }
        ),
        regia_render::contract_row!(
            "contact-proxy.wgsl,contact-vt.wgsl,contact-ee.wgsl",
            "ContactParams",
            GpuContactParams {
                counts,
                bases,
                material,
                friction,
            }
        ),
        regia_render::contract_row!(
            "contact-proxy.wgsl,dat-apply.wgsl",
            "BodyProxy",
            GpuBodyProxy {
                a_radius,
                b_friction,
                a_start,
                b_start,
            }
        ),
        regia_render::contract_row!(
            "dat-vt.wgsl,dat-ee.wgsl,dat-apply.wgsl",
            "DatParams",
            GpuDatParams {
                counts,
                bases,
                limits
            }
        ),
    ]
}

/// Every allowlist entry: `regia_render`'s, then the other crates'.
#[must_use]
pub fn allowlist() -> Vec<AllowEntry> {
    let mut allow = regia_render::render_contract_allowlist();
    allow.extend_from_slice(OTHER_CRATES_ALLOWLIST);
    allow
}

const FIRST_TABLE: &str = "no row yet: the struct was bound before this list had its first table (b73986eb3 left it \
     empty while `plain_sources` already held these modules, so the ratchet was red from its start; ADR-5802); \
     convert when a row is written";

const NEW_TO_THE_SCAN: &str = "no row yet: the module joined `plain_sources` with ADR-5802 (the product viewer and \
     jewelry looks shaders, which no check-shaders list reached); convert when a row is written";

const MERGED_IN_THE_ROLL_UP: &str = "no row yet: the module reached this list through the integ-v049 roll-up \
     (integfix-vfx-lite-determinism's gather pass, ADR-5991; ADR-5993); convert when a row is written";

/// Bound structs of the crates outside `regia_render` with no row yet. Sorted by file, then
/// struct; the list only shrinks.
const OTHER_CRATES_ALLOWLIST: &[AllowEntry] = &[
    AllowEntry {
        file: "atrous.wgsl",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "draw2d.wgsl",
        wgsl_struct: "U",
        reason: "no row yet: regia_quick's private `draw2d::gpu::Uniform` (size, encode, pad; 16 bytes), which xtask \
                 cannot name (regia_quick is not an xtask dependency); added with draw2d.wgsl to `plain_sources` at \
                 integ-v06r; convert when gpu-2d-drawlist's owner writes the row",
    },
    AllowEntry {
        file: "fluid_flip.wgsl",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass_cull.wgsl",
        wgsl_struct: "GrassClasses",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass_cull.wgsl",
        wgsl_struct: "GrassDrawArgs",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass_cull.wgsl",
        wgsl_struct: "GrassInst",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass_cull.wgsl",
        wgsl_struct: "GrassParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass_cull.wgsl",
        wgsl_struct: "GrassPatch",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "CascadeVp",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "ContactParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "EngineCsm",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "GrassClasses",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "GrassInst",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "GrassLod",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "GrassParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "Material",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "Node",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "ScorchUniform",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "Terrain",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "grass.wgsl",
        wgsl_struct: "VtParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor_cull.wgsl",
        wgsl_struct: "ImpInstance",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor_cull.wgsl",
        wgsl_struct: "ImpParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor_cull.wgsl",
        wgsl_struct: "ImpProto",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "CascadeVp",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "ContactParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "EngineCsm",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "ImpInstance",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "ImpParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "ImpProto",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "Material",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "Node",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "ScorchUniform",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "Terrain",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "impostor.wgsl",
        wgsl_struct: "VtParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "lbvh-refit.wgsl",
        wgsl_struct: "RefitNode",
        reason: "the 32 bytes of `GpuLbvhNode` as eight atomic words, so no field maps to a Rust field; the \
                 `LbvhNode` row checks the layout in the passes that read the tree",
    },
    AllowEntry {
        file: "lightmap_bake.wgsl",
        wgsl_struct: "Accum",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "lightmap_bake.wgsl",
        wgsl_struct: "Emitter",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "lightmap_bake.wgsl",
        wgsl_struct: "Light",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "lightmap_bake.wgsl",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "lightmap_bake.wgsl",
        wgsl_struct: "Task",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "lightmap_bake.wgsl",
        wgsl_struct: "Tri",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "looks.wgsl",
        wgsl_struct: "Frame",
        reason: NEW_TO_THE_SCAN,
    },
    AllowEntry {
        file: "looks.wgsl",
        wgsl_struct: "Object",
        reason: NEW_TO_THE_SCAN,
    },
    AllowEntry {
        file: "portal.wgsl",
        wgsl_struct: "Uniforms",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "pt.wgsl",
        wgsl_struct: "Pass",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "scatter.wgsl",
        wgsl_struct: "ScatterParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "sprite2d.wgsl",
        wgsl_struct: "View",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "terrain.wgsl",
        wgsl_struct: "ContactParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "terrain.wgsl",
        wgsl_struct: "EllFrame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "terrain.wgsl",
        wgsl_struct: "EllLight",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "terrain.wgsl",
        wgsl_struct: "EllShadowTile",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "terrain.wgsl",
        wgsl_struct: "VtParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "ui-overlay.wgsl",
        wgsl_struct: "BlurUniforms",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "ui-overlay.wgsl",
        wgsl_struct: "ScreenUniforms",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "ui-world.wgsl",
        wgsl_struct: "Panel",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx child emit",
        wgsl_struct: "ChildInit",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx child emit",
        wgsl_struct: "EventLink",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx child emit",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx child emit",
        wgsl_struct: "VfxEvent",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx decal",
        wgsl_struct: "Decal",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx decal",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx decal",
        wgsl_struct: "TileQuad",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx event prepare",
        wgsl_struct: "EventLink",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx event prepare",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx event prepare",
        wgsl_struct: "VfxEvent",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx mesh particle render",
        wgsl_struct: "Emitter",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx mesh particle render",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx particle graph",
        wgsl_struct: "Emitter",
        reason: "no row yet: the material-graph billboards are the `vfx particle render` module with the fragment \
                 stage swapped, so they bind the same `Emitter` (no row there either); convert with it",
    },
    AllowEntry {
        file: "vfx particle graph",
        wgsl_struct: "Frame",
        reason: "no row yet: the material-graph billboards are the `vfx particle render` module with the fragment \
                 stage swapped, so they bind the same `Frame` (no row there either); convert with it",
    },
    AllowEntry {
        file: "vfx particle render",
        wgsl_struct: "Emitter",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx particle render",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx radix setup",
        wgsl_struct: "SetupParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx radix setup",
        wgsl_struct: "SortConsts",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx radix sort",
        wgsl_struct: "PassParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx radix sort",
        wgsl_struct: "SortConsts",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx sim",
        wgsl_struct: "Emitter",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx sim",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx sim",
        wgsl_struct: "SpawnJob",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx sim",
        wgsl_struct: "VfxEvent",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx soft_half_res.wgsl",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx soft upsample",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx sort",
        wgsl_struct: "SortParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx trail",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "viewer contact_shadow.wgsl",
        wgsl_struct: "FrameBlock",
        reason: NEW_TO_THE_SCAN,
    },
    AllowEntry {
        file: "viewer contact_shadow.wgsl",
        wgsl_struct: "MaterialBlock",
        reason: NEW_TO_THE_SCAN,
    },
    AllowEntry {
        file: "viewer entry.wgsl",
        wgsl_struct: "FrameBlock",
        reason: NEW_TO_THE_SCAN,
    },
    AllowEntry {
        file: "viewer entry.wgsl",
        wgsl_struct: "MaterialBlock",
        reason: NEW_TO_THE_SCAN,
    },
    AllowEntry {
        file: "vt.wgsl",
        wgsl_struct: "VtReduce",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "Bodies",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "Frame",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "Obstacles",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "Ocean",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "Shore",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "Swell",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_body.wgsl",
        wgsl_struct: "TileParams",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "water_ocean.wgsl",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "xr_eye_composite.wgsl",
        wgsl_struct: "Params",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "xr_mirror.wgsl",
        wgsl_struct: "Mirror",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "xr_quad.wgsl",
        wgsl_struct: "Panel",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "xr_stereo_forward.wgsl",
        wgsl_struct: "Object",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "xr_stereo_forward.wgsl",
        wgsl_struct: "Single",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "xr_stereo_forward.wgsl",
        wgsl_struct: "Stereo",
        reason: FIRST_TABLE,
    },
    AllowEntry {
        file: "vfx gather",
        wgsl_struct: "Frame",
        reason: MERGED_IN_THE_ROLL_UP,
    },
];

/// The ratchet over all shaders.
///
/// # Errors
///
/// A module fails to compose or parse.
pub fn report() -> Result<ContractReport, String> {
    let plain = crate::dx12_shaders::plain_sources();
    let plain: Vec<(&str, &str)> = plain.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect();
    let composed = crate::dx12_shaders::composed_sources();
    regia_render::ratchet_sources(true, &plain, &composed, &rows(), &allowlist())
}

/// The binding counts of every preset of `scope` against the device-class limits.
#[must_use]
pub fn limits(scope: MatrixScope) -> LimitsReport {
    regia_render::run_shader_limits(&regia_render::shader_matrix_inputs(scope))
}

#[cfg(test)]
mod tests {
    /// Every uniform and storage struct of every engine shader is checked against its Rust type or
    /// listed with a reason; the list only shrinks.
    #[test]
    fn every_bound_struct_of_the_engine_is_checked_or_allowed() {
        let report = super::report().expect("compose");
        assert!(
            report.ok(),
            "{} problems:\n{}",
            report.problems().len(),
            report.problems().join("\n")
        );
    }
}

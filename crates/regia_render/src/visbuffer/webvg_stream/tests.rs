// SPDX-License-Identifier: MPL-2.0
//! Unit tests for web virtual-geometry streaming (spec 147 § 4, acceptance rows S1–S10).
//!
//! Uses a hand-built VGPK v1 fixture matching spec 147 § 3 byte-for-byte, an in-memory HTTP
//! Range source recording every requested span, and caller-supplied frame counters (no
//! sockets, no wall-clock calls, no golden images).

use std::sync::Mutex;

use super::*;

/// Spec 147 § 3 page specification used to build deterministic VGPK v1 fixtures for tests.
struct FixturePageSpec {
    page_id: u32,
    lod_band: u32,
    is_root: bool,
    centroid: [f32; 3],
    cluster_count: u32,
    triangle_count: u32,
    decoded_bytes: u32,
    /// Extra deterministic bytes placed inside the `VMZ8` codec blob after the 4-byte magic.
    codec_seed: Vec<u8>,
}

/// Builds a spec 147 § 3 compliant VGPK v1 pack byte vector using the canonical § 4.1
/// Hilbert ranking and directory sort.
fn build_vgpk_v1_fixture(
    mesh_aabb: WebvgBoundsAabb,
    specs: &[FixturePageSpec],
) -> (Vec<u8>, WebvgStreamPackHeader, Vec<WebvgStreamDirectoryEntry>) {
    let order_inputs: Vec<WebvgPageOrderInput> = specs
        .iter()
        .map(|s| WebvgPageOrderInput {
            page_id: s.page_id,
            lod_band: s.lod_band,
            is_root: s.is_root,
            centroid: s.centroid,
        })
        .collect();
    let ordered = order_webvg_pages(&order_inputs, mesh_aabb).expect("valid fixture ordering");

    let page_count = ordered.len() as u32;
    let payload_offset = (WEBVG_PACK_HEADER_BYTES + ordered.len() * WEBVG_DIRECTORY_ENTRY_BYTES) as u64;
    let mut payloads: Vec<u8> = Vec::new();
    let mut entries: Vec<WebvgStreamDirectoryEntry> = Vec::with_capacity(ordered.len());
    let mut cluster_cursor = 0u32;
    let mut max_band = 0u32;
    let mut root_count = 0u32;

    for ord in &ordered {
        let spec = specs
            .iter()
            .find(|s| s.page_id == ord.page_id)
            .expect("spec exists for ordered page");
        // Pad to 4-byte boundary with zero bytes between payloads (spec 147 § 3.2).
        while !(payload_offset + payloads.len() as u64).is_multiple_of(4) {
            payloads.push(0);
        }
        let file_offset = payload_offset + payloads.len() as u64;
        let flags = if spec.is_root {
            root_count += 1;
            WEBVG_PAGE_FLAG_ROOT
        } else {
            0
        };
        max_band = max_band.max(spec.lod_band);

        // Codec blob begins with little-endian VMZ8 magic 0x385A4D56 (spec 147 § 3.3).
        let mut codec_blob = Vec::with_capacity(4 + spec.codec_seed.len());
        codec_blob.extend_from_slice(&WEBVG_VMZ8_MAGIC.to_le_bytes());
        codec_blob.extend_from_slice(&spec.codec_seed);

        let page_header = WebvgStreamPageHeader {
            version: WEBVG_PAGE_VERSION,
            flags,
            cluster_count: spec.cluster_count,
            triangle_count: spec.triangle_count,
            decoded_bytes: spec.decoded_bytes,
            codec_bytes: codec_blob.len() as u32,
        };
        let payload_length = (WEBVG_PAGE_HEADER_BYTES + codec_blob.len()) as u32;
        payloads.extend_from_slice(&page_header.to_bytes());
        payloads.extend_from_slice(&codec_blob);

        entries.push(WebvgStreamDirectoryEntry {
            page_id: spec.page_id,
            lod_band: spec.lod_band,
            hilbert_rank: ord.hilbert_rank,
            flags,
            payload_length,
            decoded_bytes: spec.decoded_bytes,
            cluster_begin: cluster_cursor,
            cluster_count: spec.cluster_count,
            payload_file_offset: file_offset,
        });
        cluster_cursor += spec.cluster_count;
    }

    let mut body_after_header =
        Vec::with_capacity(entries.len() * WEBVG_DIRECTORY_ENTRY_BYTES + payloads.len());
    for entry in &entries {
        body_after_header.extend_from_slice(&entry.to_bytes());
    }
    body_after_header.extend_from_slice(&payloads);

    let digest = blake3::hash(&body_after_header);
    let center = mesh_aabb.center();
    let (_, side) = mesh_aabb.cube_origin_and_side();
    let header = WebvgStreamPackHeader {
        version: WEBVG_PACK_VERSION,
        flags: WEBVG_PACK_FLAG_STREAMING_ORDER,
        page_count,
        cluster_count: cluster_cursor,
        source_vertex_count: cluster_cursor * 16,
        source_index_count: cluster_cursor * 36,
        lod_band_count: max_band + 1,
        hilbert_order: WEBVG_HILBERT_ORDER,
        first_view_pages: root_count.max(1),
        bounds: [center[0], center[1], center[2], side * 0.866_025_4],
        directory_offset: WEBVG_PACK_HEADER_BYTES as u64,
        payload_offset,
        content_blake3: *digest.as_bytes(),
    };

    let mut pack_bytes = Vec::with_capacity(WEBVG_PACK_HEADER_BYTES + body_after_header.len());
    pack_bytes.extend_from_slice(&header.to_bytes());
    pack_bytes.extend_from_slice(&body_after_header);

    (pack_bytes, header, entries)
}

/// Deterministic fixture decoder validating the `VGPG`/`VMZ8` blob and expanding it into
/// `decoded_bytes` via BLAKE3 XOF so isolated and non-isolated turns can be compared
/// byte-for-byte while recording every `use_shared_memory` flag observed.
struct RecordingFixtureDecoder {
    observed_shared_flags: Mutex<Vec<(u32, bool)>>,
}

impl RecordingFixtureDecoder {
    fn new() -> Self {
        Self {
            observed_shared_flags: Mutex::new(Vec::new()),
        }
    }

    fn observed(&self) -> Vec<(u32, bool)> {
        self.observed_shared_flags.lock().expect("test mutex").clone()
    }
}

impl WebvgPageDecoder for RecordingFixtureDecoder {
    fn decode_page(&self, job: &WebvgDecodeJob<'_>) -> Result<Vec<u8>, WebvgStreamError> {
        self.observed_shared_flags
            .lock()
            .expect("test mutex")
            .push((job.page_id, job.use_shared_memory));

        let mut hasher = blake3::Hasher::new();
        hasher.update(&job.page_id.to_le_bytes());
        hasher.update(job.codec_blob);
        hasher.update(job.codebook);
        let mut out = vec![0u8; job.entry.decoded_bytes as usize];
        hasher.finalize_xof().fill(&mut out);
        Ok(out)
    }
}

fn three_page_fixture() -> (Vec<u8>, WebvgStreamPackHeader, Vec<WebvgStreamDirectoryEntry>) {
    let aabb = WebvgBoundsAabb::new([0.0, 0.0, 0.0], [10.0, 10.0, 10.0]);
    let specs = [
        FixturePageSpec {
            page_id: 10,
            lod_band: 2,
            is_root: true,
            centroid: [5.0, 5.0, 5.0],
            cluster_count: 1,
            triangle_count: 12,
            decoded_bytes: 512,
            codec_seed: vec![0xAA; 48],
        },
        FixturePageSpec {
            page_id: 20,
            lod_band: 1,
            is_root: false,
            centroid: [2.0, 3.0, 4.0],
            cluster_count: 2,
            triangle_count: 24,
            decoded_bytes: 4096,
            codec_seed: vec![0xBB; 64],
        },
        FixturePageSpec {
            page_id: 30,
            lod_band: 0,
            is_root: false,
            centroid: [8.0, 7.0, 6.0],
            cluster_count: 3,
            triangle_count: 36,
            decoded_bytes: 4097,
            codec_seed: vec![0xCC; 80],
        },
    ];
    build_vgpk_v1_fixture(aabb, &specs)
}

#[test]
fn s1_hilbert3d_bits1_all_eight_cells() {
    let expected = [
        ((0, 0, 0), 0),
        ((0, 0, 1), 1),
        ((0, 1, 1), 2),
        ((0, 1, 0), 3),
        ((1, 1, 0), 4),
        ((1, 1, 1), 5),
        ((1, 0, 1), 6),
        ((1, 0, 0), 7),
    ];
    for ((x, y, z), rank) in expected {
        assert_eq!(
            hilbert3d(x, y, z, 1).expect("bits=1 valid"),
            rank,
            "hilbert3d({x}, {y}, {z}, 1)"
        );
    }
}

#[test]
fn s2_hilbert3d_origin_and_bits2_and_zero_error() {
    assert_eq!(hilbert3d(0, 0, 0, 1).expect("bits=1"), 0);
    assert_eq!(hilbert3d(0, 0, 0, 2).expect("bits=2"), 0);
    assert_eq!(hilbert3d(0, 0, 0, 8).expect("bits=8"), 0);
    assert_eq!(hilbert3d(1, 0, 0, 2).expect("1,0,0 at bits=2"), 3);

    let err_zero = hilbert3d(0, 0, 0, 0).expect_err("bits=0 must error");
    assert_eq!(err_zero, WebvgStreamError::InvalidHilbertBits { bits: 0 });

    let err_large =
        hilbert3d(0, 0, 0, WEBVG_MAX_HILBERT_BITS + 1).expect_err("bits above u64 capacity must error");
    assert_eq!(
        err_large,
        WebvgStreamError::InvalidHilbertBits {
            bits: WEBVG_MAX_HILBERT_BITS + 1
        }
    );

    let err_coord = hilbert3d(256, 0, 0, 8).expect_err("coord >= 2^bits must error");
    assert_eq!(
        err_coord,
        WebvgStreamError::InvalidHilbertCoordinate {
            axis: "x",
            value: 256,
            limit: 256,
        }
    );
}

#[test]
fn hilbert3d_bijection_and_unit_manhattan_steps_for_orders_1_to_3() {
    for bits in 1..=3 {
        let side = 1u32 << bits;
        let total = 1usize << (3 * bits);
        let mut inverse: Vec<Option<(u32, u32, u32)>> = vec![None; total];

        for x in 0..side {
            for y in 0..side {
                for z in 0..side {
                    let rank = hilbert3d(x, y, z, bits).expect("in range") as usize;
                    assert!(rank < total);
                    assert!(inverse[rank].is_none(), "duplicate rank {rank} at bits={bits}");
                    inverse[rank] = Some((x, y, z));
                }
            }
        }

        for pair in inverse.windows(2) {
            let (x0, y0, z0) = pair[0].expect("surjective");
            let (x1, y1, z1) = pair[1].expect("surjective");
            let manhattan = x0.abs_diff(x1) + y0.abs_diff(y1) + z0.abs_diff(z1);
            assert_eq!(
                manhattan, 1,
                "consecutive Hilbert cells must be face-adjacent (bits={bits})"
            );
        }
    }
}

#[test]
fn hilbert_cell_cube_expansion_and_degenerate_aabb() {
    // Longest axis is X = 4.0, so Y and Z also divide by 4.0 (cube expansion, spec 147 § 4.1).
    let aabb = WebvgBoundsAabb::new([1.0, 2.0, 3.0], [5.0, 3.0, 4.0]);
    assert_eq!(aabb.cube_origin_and_side(), ([1.0, 2.0, 3.0], 4.0));
    assert_eq!(hilbert_cell([1.0, 2.0, 3.0], aabb, 8).expect("min"), [0, 0, 0]);
    assert_eq!(
        hilbert_cell([3.0, 3.0, 4.0], aabb, 8).expect("mid"),
        [128, 64, 64]
    );
    assert_eq!(
        hilbert_cell([5.0, 6.0, 7.0], aabb, 8).expect("upper clamp"),
        [255, 255, 255]
    );
    assert_eq!(
        hilbert_cell([-10.0, 2.0, 3.0], aabb, 8).expect("lower clamp"),
        [0, 0, 0]
    );

    // Zero-side degenerate AABB falls back to side = 1.0 without dividing by zero.
    let point_aabb = WebvgBoundsAabb::new([2.0, 2.0, 2.0], [2.0, 2.0, 2.0]);
    assert_eq!(point_aabb.cube_origin_and_side(), ([2.0, 2.0, 2.0], 1.0));
    assert_eq!(
        hilbert_cell([2.5, 2.0, 2.0], point_aabb, 8).expect("degenerate"),
        [128, 0, 0]
    );

    let centroid =
        page_centroid_from_centers(&[[0.0, 2.0, 4.0], [4.0, 6.0, 8.0]]).expect("non-empty centers");
    assert_eq!(centroid, [2.0, 4.0, 6.0]);
}

#[test]
fn s3_directory_sort_root_coarse_fine_and_deterministic() {
    let aabb = WebvgBoundsAabb::new([0.0, 0.0, 0.0], [16.0, 16.0, 16.0]);
    // Unsorted order: fine first, then coarse, then root.
    let pages = [
        WebvgPageOrderInput {
            page_id: 50,
            lod_band: 0,
            is_root: false,
            centroid: [14.0, 14.0, 14.0],
        },
        WebvgPageOrderInput {
            page_id: 20,
            lod_band: 2,
            is_root: false,
            centroid: [3.0, 2.0, 1.0],
        },
        WebvgPageOrderInput {
            page_id: 99,
            lod_band: 3,
            is_root: true,
            centroid: [8.0, 8.0, 8.0],
        },
    ];

    let first = order_webvg_pages(&pages, aabb).expect("first sort");
    let second = order_webvg_pages(&pages, aabb).expect("second sort");
    assert_eq!(first, second, "same centroids must sort deterministically");

    let ids: Vec<u32> = first.iter().map(|p| p.page_id).collect();
    assert_eq!(ids, vec![99, 20, 50], "order must be root, coarse, fine");
    assert_eq!(first[0].hilbert_rank, 0, "root pages store hilbert_rank 0");

    // Verify tie-breaking: roots by ascending page_id, non-roots by (lod_band desc, hilbert asc, page_id asc).
    let tie_pages = [
        WebvgPageOrderInput {
            page_id: 7,
            lod_band: 3,
            is_root: true,
            centroid: [15.0, 15.0, 15.0],
        },
        WebvgPageOrderInput {
            page_id: 3,
            lod_band: 2,
            is_root: true,
            centroid: [0.0, 0.0, 0.0],
        },
        WebvgPageOrderInput {
            page_id: 12,
            lod_band: 1,
            is_root: false,
            centroid: [2.0, 2.0, 2.0],
        },
        WebvgPageOrderInput {
            page_id: 8,
            lod_band: 1,
            is_root: false,
            centroid: [2.0, 2.0, 2.0],
        },
        WebvgPageOrderInput {
            page_id: 15,
            lod_band: 1,
            is_root: false,
            centroid: [14.0, 1.0, 1.0],
        },
    ];
    let sorted = order_webvg_pages(&tie_pages, aabb).expect("tie sort");
    let tie_ids: Vec<u32> = sorted.iter().map(|p| p.page_id).collect();
    assert_eq!(tie_ids[0..2], [3, 7], "roots sorted by ascending page_id");
    // Same centroid => same hilbert_rank => page_id 8 precedes 12.
    let pos8 = tie_ids.iter().position(|&id| id == 8).expect("page 8");
    let pos12 = tie_ids.iter().position(|&id| id == 12).expect("page 12");
    assert_eq!(sorted[pos8].hilbert_rank, sorted[pos12].hilbert_rank);
    assert!(pos8 < pos12);

    // Re-building the same VGPK fixture twice produces bit-identical bytes.
    let (bytes_a, _, _) = three_page_fixture();
    let (bytes_b, _, _) = three_page_fixture();
    assert_eq!(bytes_a, bytes_b);
}

#[test]
fn s4_range_coalesce_100b_gap_and_200_whole_file_denied() {
    // Two payloads under 1 KiB separated by a 100-byte intervening gap.
    let mut backing = vec![0xEEu8; 2048];
    let payload_a: Vec<u8> = (0u8..200).collect();
    let payload_b: Vec<u8> = (0u8..240).map(|b| b.wrapping_mul(3)).collect();
    backing[256..456].copy_from_slice(&payload_a);
    // 100 bytes gap: [456..556)
    backing[556..796].copy_from_slice(&payload_b);

    let reqs = [
        WebvgRangePageRequest {
            page_id: 2,
            file_offset: 556,
            payload_length: 240,
        },
        WebvgRangePageRequest {
            page_id: 1,
            file_offset: 256,
            payload_length: 200,
        },
    ];
    let planned = plan_page_ranges(&reqs).expect("coalesce succeeds");
    assert_eq!(planned.len(), 1, "100-byte gap must coalesce into one range");
    assert_eq!(
        planned[0].range,
        WebvgByteRange {
            start: 256,
            end_inclusive: 795,
        }
    );
    assert_eq!(planned[0].range.byte_len().expect("len"), 540);
    assert_eq!(planned[0].range.to_http_range_header(), "bytes=256-795");

    // 206 Partial Content succeeds and slices both payloads cleanly, ignoring the 100 gap bytes.
    let mut client = WebvgRangeClient::new(InMemoryRangeSource::partial_206(backing.clone()));
    let fetched = client
        .fetch_planned_ranges(&planned)
        .expect("206 partial content");
    assert_eq!(client.source().recorded_ranges(), &[planned[0].range]);
    assert_eq!(fetched.len(), 2);
    assert_eq!(fetched[0].page_id, 1);
    assert_eq!(fetched[0].payload, payload_a);
    assert_eq!(fetched[1].page_id, 2);
    assert_eq!(fetched[1].payload, payload_b);

    // Source returning 200 with the whole file yields webvg_range_denied and zero decoded pages.
    let (pack_bytes, _, _) = three_page_fixture();
    let mut pipeline = WebvgStreamPipeline::open(InMemoryRangeSource::partial_206(pack_bytes), false, 8)
        .expect("open index with 206");
    pipeline
        .client_mut()
        .source_mut()
        .set_mode(InMemoryRangeMode::WholeFile200);
    let err = pipeline
        .request_pages(&[10, 20], &[])
        .expect_err("HTTP 200 whole file must be denied");
    assert_eq!(err.code(), WEBVG_CODE_RANGE_DENIED);
    assert!(matches!(err, WebvgStreamError::RangeDenied { status: 200, .. }));
    assert_eq!(pipeline.scheduler().pending_count(), 0);
    assert_eq!(pipeline.scheduler().total_decoded_pages(), 0);
    assert_eq!(pipeline.arena().stats().resident_pages, 0);

    // Other malformed 206 responses are also refused as webvg_range_denied.
    for mode in [
        InMemoryRangeMode::MissingContentRange,
        InMemoryRangeMode::TruncatedBody,
        InMemoryRangeMode::MismatchedContentRange,
    ] {
        let mut bad_client = WebvgRangeClient::new(InMemoryRangeSource::new(backing.clone(), mode));
        let err = bad_client
            .fetch_planned_ranges(&planned)
            .expect_err("malformed 206 must be denied");
        assert_eq!(err.code(), WEBVG_CODE_RANGE_DENIED);
    }
}

#[test]
fn s5_range_gap_16385_stays_two_ranges_and_16384_merges() {
    let start_a = 1024u64;
    let len_a = 256u32;
    let end_a_excl = start_a + u64::from(len_a);

    // Exact boundary: 16384-byte gap merges into one range.
    let merge_reqs = [
        WebvgRangePageRequest {
            page_id: 1,
            file_offset: start_a,
            payload_length: len_a,
        },
        WebvgRangePageRequest {
            page_id: 2,
            file_offset: end_a_excl + WEBVG_RANGE_COALESCE_GAP_BYTES,
            payload_length: 256,
        },
    ];
    let merged = plan_page_ranges(&merge_reqs).expect("16384 gap merges");
    assert_eq!(merged.len(), 1);
    assert_eq!(
        merged[0].range.byte_len().expect("len"),
        256 + WEBVG_RANGE_COALESCE_GAP_BYTES + 256
    );

    // S5: 16385-byte gap stays two ranges.
    let split_reqs = [
        WebvgRangePageRequest {
            page_id: 1,
            file_offset: start_a,
            payload_length: len_a,
        },
        WebvgRangePageRequest {
            page_id: 2,
            file_offset: end_a_excl + WEBVG_RANGE_COALESCE_GAP_BYTES + 1,
            payload_length: 256,
        },
    ];
    let split = plan_page_ranges(&split_reqs).expect("16385 gap splits");
    assert_eq!(split.len(), 2, "16385-byte gap must remain two ranges");
    assert_eq!(
        split[0].range,
        WebvgByteRange {
            start: start_a,
            end_inclusive: end_a_excl - 1,
        }
    );
    assert_eq!(
        split[1].range,
        WebvgByteRange {
            start: end_a_excl + 16_385,
            end_inclusive: end_a_excl + 16_385 + 255,
        }
    );

    // Execute against an in-memory source and assert it recorded exactly two ranges.
    let backing = vec![0x42u8; (end_a_excl + 16_385 + 512) as usize];
    let mut client = WebvgRangeClient::new(InMemoryRangeSource::partial_206(backing));
    let pages = client.fetch_planned_ranges(&split).expect("two 206 ranges");
    assert_eq!(pages.len(), 2);
    assert_eq!(client.source().recorded_ranges().len(), 2);
}

#[test]
fn s6_range_100b_gap_over_1mib_stays_two_ranges() {
    let start_a = 4096u64;
    let gap = 100u64;

    // Exact 1 MiB inclusive merged span merges into one range.
    let len_a_exact = 524_238u32;
    let len_b_exact = 524_238u32;
    assert_eq!(
        u64::from(len_a_exact) + gap + u64::from(len_b_exact),
        WEBVG_RANGE_MAX_SPAN_BYTES
    );
    let exact_reqs = [
        WebvgRangePageRequest {
            page_id: 1,
            file_offset: start_a,
            payload_length: len_a_exact,
        },
        WebvgRangePageRequest {
            page_id: 2,
            file_offset: start_a + u64::from(len_a_exact) + gap,
            payload_length: len_b_exact,
        },
    ];
    let exact_plan = plan_page_ranges(&exact_reqs).expect("exact 1 MiB");
    assert_eq!(exact_plan.len(), 1);
    assert_eq!(
        exact_plan[0].range.byte_len().expect("len"),
        WEBVG_RANGE_MAX_SPAN_BYTES
    );

    // S6: 100-byte gap whose merged span passes 1 MiB (by 1 byte) stays two ranges.
    let over_reqs = [
        WebvgRangePageRequest {
            page_id: 1,
            file_offset: start_a,
            payload_length: len_a_exact + 1,
        },
        WebvgRangePageRequest {
            page_id: 2,
            file_offset: start_a + u64::from(len_a_exact + 1) + gap,
            payload_length: len_b_exact,
        },
    ];
    let over_plan = plan_page_ranges(&over_reqs).expect("over 1 MiB splits");
    assert_eq!(
        over_plan.len(),
        2,
        "100-byte gap exceeding 1 MiB merged span must remain two ranges"
    );
    assert_eq!(over_plan[0].pages.len(), 1);
    assert_eq!(over_plan[1].pages.len(), 1);
}

#[test]
fn s7_arena_slot_rounding_100_4096_4097() {
    assert_eq!(slots_for_decoded_bytes(100), 1);
    assert_eq!(slots_for_decoded_bytes(4096), 1);
    assert_eq!(slots_for_decoded_bytes(4097), 2);

    let mut arena = WebvgPageArena::new(8);
    let empty_protected = WebvgProtectedSet::new();

    let a = arena.insert(1, 100, 0, &empty_protected).expect("insert 100B");
    let b = arena.insert(2, 4096, 0, &empty_protected).expect("insert 4096B");
    let c = arena.insert(3, 4097, 0, &empty_protected).expect("insert 4097B");

    assert_eq!(a.allocation.slot_count, 1);
    assert_eq!(b.allocation.slot_count, 1);
    assert_eq!(c.allocation.slot_count, 2);
    assert_eq!(
        a.allocation.byte_offset,
        u64::from(a.allocation.first_slot) * u64::from(WEBVG_ARENA_SLOT_BYTES)
    );
    assert_eq!(
        b.allocation.byte_offset,
        u64::from(b.allocation.first_slot) * u64::from(WEBVG_ARENA_SLOT_BYTES)
    );
    assert_eq!(
        c.allocation.byte_offset,
        u64::from(c.allocation.first_slot) * u64::from(WEBVG_ARENA_SLOT_BYTES)
    );

    let stats = arena.stats();
    assert_eq!(stats.total_slots, 8);
    assert_eq!(stats.used_slots, 4);
    assert_eq!(stats.free_slots, 4);
    assert_eq!(stats.resident_pages, 3);
    assert_eq!(stats.capacity_bytes, 8 * 4096);
    assert_eq!(stats.used_bytes, 4 * 4096);
    assert_eq!(stats.protected_drops, 0);

    // Check demo defaults match spec 147 § 4.3 (32 MiB laptop, 16 MiB phone).
    assert_eq!(
        WebvgPageArena::laptop_default().stats().capacity_bytes,
        32 * 1024 * 1024
    );
    assert_eq!(
        WebvgPageArena::phone_default().stats().capacity_bytes,
        16 * 1024 * 1024
    );
}

#[test]
fn s8_arena_lru_eviction_and_protected_set_refusal() {
    const PAGE_A: u32 = 100;
    const PAGE_B: u32 = 200;
    const PAGE_C: u32 = 300;
    const PAGE_D: u32 = 400;
    const PAGE_HUGE: u32 = 500;

    // 1. Fill a 2-slot arena with A and B. Touch A on frame 1 and B on frame 2.
    //    Insert C (1 slot) with neither protected: A is evicted, B stays.
    let mut arena = WebvgPageArena::new(2);
    let none = WebvgProtectedSet::new();
    arena.insert(PAGE_A, 4096, 0, &none).expect("insert A");
    arena.insert(PAGE_B, 4096, 0, &none).expect("insert B");
    arena.touch(PAGE_A, 1).expect("touch A frame 1");
    arena.touch(PAGE_B, 2).expect("touch B frame 2");

    let ins_c = arena.insert(PAGE_C, 4096, 3, &none).expect("evict A for C");
    assert_eq!(ins_c.evicted, vec![PAGE_A]);
    assert!(!arena.contains(PAGE_A));
    assert!(arena.contains(PAGE_B));
    assert!(arena.contains(PAGE_C));

    // 2. Second insert needing a slot while A is protected (older frame 1) and B is not
    //    (frame 2) evicts B and keeps A.
    let mut arena2 = WebvgPageArena::new(2);
    arena2.insert(PAGE_A, 4096, 0, &none).expect("insert A");
    arena2.insert(PAGE_B, 4096, 0, &none).expect("insert B");
    arena2.touch(PAGE_A, 1).expect("touch A frame 1");
    arena2.touch(PAGE_B, 2).expect("touch B frame 2");

    let protect_a = WebvgProtectedSet::from_pages([PAGE_A]);
    let ins_d = arena2
        .insert(PAGE_D, 4096, 3, &protect_a)
        .expect("evict unprotected B while A is protected");
    assert_eq!(ins_d.evicted, vec![PAGE_B]);
    assert!(arena2.contains(PAGE_A));
    assert!(!arena2.contains(PAGE_B));
    assert!(arena2.contains(PAGE_D));
    assert_eq!(arena2.protected_drops(), 0);

    // 3. Insert needing every slot while both A and B are protected returns
    //    webvg_arena_exhausted and drops neither.
    let mut arena3 = WebvgPageArena::new(2);
    arena3.insert(PAGE_A, 4096, 1, &none).expect("insert A");
    arena3.insert(PAGE_B, 4096, 2, &none).expect("insert B");
    let protect_both = WebvgProtectedSet::from_pages([PAGE_A, PAGE_B]);

    let err = arena3
        .insert(PAGE_HUGE, 2 * 4096, 3, &protect_both)
        .expect_err("cannot evict protected pages");
    assert_eq!(err.code(), WEBVG_CODE_ARENA_EXHAUSTED);
    assert!(arena3.contains(PAGE_A));
    assert!(arena3.contains(PAGE_B));
    assert!(!arena3.contains(PAGE_HUGE));
    assert_eq!(arena3.protected_drops(), 0);
    assert_eq!(arena3.stats().exhaustion_count, 1);

    // 4. Tie-break on equal frame: evict smallest page_id first.
    let mut arena4 = WebvgPageArena::new(2);
    arena4.insert(50, 4096, 5, &none).expect("insert 50");
    arena4.insert(10, 4096, 5, &none).expect("insert 10");
    let ins_tie = arena4
        .insert(99, 4096, 6, &none)
        .expect("tie-break by smallest page_id");
    assert_eq!(ins_tie.evicted, vec![10]);
    assert!(!arena4.contains(10));
    assert!(arena4.contains(50));
    assert!(arena4.contains(99));

    // 5. Protected cut plus transitive DAG ancestors (including cycle safety) and atomic
    //    exhaustion rollback when unprotected eviction still cannot yield a contiguous run.
    let protected_dag = WebvgProtectedSet::from_cut_and_ancestors([30], |id| match id {
        30 => vec![20],
        20 => vec![10],
        10 => vec![10], // self-cycle must terminate
        _ => vec![],
    });
    assert!(protected_dag.contains(30));
    assert!(protected_dag.contains(20));
    assert!(protected_dag.contains(10));

    let mut frag = WebvgPageArena::new(4);
    frag.insert(10, 4096, 1, &none).expect("slot 0");
    frag.insert(99, 4096, 2, &none).expect("slot 1 (unprotected)");
    frag.insert(20, 4096, 3, &none).expect("slot 2");
    frag.insert(98, 4096, 4, &none).expect("slot 3 (unprotected)");
    // Protected pages sit at slots 0 and 2, so max contiguous free is 1 even if 99 & 98 evict.
    let err_frag = frag
        .insert(77, 2 * 4096, 5, &protected_dag)
        .expect_err("no contiguous 2-slot run without dropping protected 10 or 20");
    assert_eq!(err_frag.code(), WEBVG_CODE_ARENA_EXHAUSTED);
    // Atomic failure: nothing was dropped.
    assert!(frag.contains(10));
    assert!(frag.contains(20));
    assert!(frag.contains(99));
    assert!(frag.contains(98));
    assert_eq!(frag.protected_drops(), 0);
}

#[test]
fn s9_and_s10_scheduler_isolated_vs_non_isolated_byte_exact() {
    let (pack_bytes, _header, entries) = three_page_fixture();
    let codebook = b"static-fixture-codebook-v1".to_vec();

    // Fetch all three pages via HTTP 206 to feed both schedulers identically.
    let mut client = WebvgRangeClient::new(InMemoryRangeSource::partial_206(pack_bytes));
    let fetched = client.fetch_pages(&entries).expect("fetch 3 pages via 206");
    assert_eq!(fetched.len(), 3);

    let queued: Vec<WebvgQueuedPage> = entries
        .iter()
        .map(|entry| {
            let f = fetched
                .iter()
                .find(|p| p.page_id == entry.page_id)
                .expect("fetched page");
            WebvgQueuedPage {
                entry: *entry,
                payload: f.payload.clone(),
                codebook: codebook.clone(),
            }
        })
        .collect();

    // S9: isolated = false -> 3 turns decode 3 pages, no shared-memory flag, reports
    // webvg_isolation_unavailable.
    let mut sched_non_iso = WebvgDecodeScheduler::new(false);
    assert!(!sched_non_iso.is_isolated());
    assert_eq!(sched_non_iso.max_pages_per_turn(), 1);
    assert_eq!(
        sched_non_iso.status_codes(),
        vec![WEBVG_CODE_ISOLATION_UNAVAILABLE]
    );
    sched_non_iso.enqueue_all(queued.clone());

    let dec_non_iso = RecordingFixtureDecoder::new();
    let mut s9_outputs = Vec::new();
    for expected_remaining in [2usize, 1, 0] {
        let turn = sched_non_iso
            .step_turn(&dec_non_iso)
            .expect("non-isolated turn succeeds");
        assert_eq!(turn.decoded.len(), 1, "isolated=false decodes 1 page per turn");
        assert_eq!(turn.remaining_queued, expected_remaining);
        assert!(!turn.used_shared_memory);
        assert!(!turn.decoded[0].used_shared_memory);
        assert!(turn.status_codes.contains(&WEBVG_CODE_ISOLATION_UNAVAILABLE));
        s9_outputs.push((turn.decoded[0].page_id, turn.decoded[0].bytes.clone()));
    }
    assert_eq!(sched_non_iso.total_turns(), 3);
    assert_eq!(sched_non_iso.total_decoded_pages(), 3);
    assert!(
        dec_non_iso.observed().iter().all(|&(_, shared)| !shared),
        "no job on isolated=false path may set use_shared_memory"
    );

    // S10: isolated = true -> 3-page queue decodes in a single turn with byte-exact match to S9.
    let mut sched_iso = WebvgDecodeScheduler::new(true);
    assert!(sched_iso.is_isolated());
    assert!(sched_iso.max_pages_per_turn() >= 3);
    assert!(sched_iso.status_codes().is_empty());
    sched_iso.enqueue_all(queued);

    let dec_iso = RecordingFixtureDecoder::new();
    let turn_iso = sched_iso.step_turn(&dec_iso).expect("isolated turn succeeds");
    assert_eq!(
        turn_iso.decoded.len(),
        3,
        "isolated=true may decode all 3 pages in one turn"
    );
    assert_eq!(turn_iso.remaining_queued, 0);
    assert!(turn_iso.used_shared_memory);
    assert!(turn_iso.status_codes.is_empty());
    assert_eq!(sched_iso.total_turns(), 1);
    assert_eq!(sched_iso.total_decoded_pages(), 3);
    assert!(dec_iso.observed().iter().all(|&(_, shared)| shared));

    let s10_outputs: Vec<(u32, Vec<u8>)> = turn_iso
        .decoded
        .into_iter()
        .map(|p| (p.page_id, p.bytes))
        .collect();
    assert_eq!(
        s10_outputs, s9_outputs,
        "isolated and non-isolated decode paths must return identical bytes"
    );
}

#[test]
fn vgpk_v1_fixture_validation_and_end_to_end_pipeline() {
    let (pack_bytes, expected_header, expected_entries) = three_page_fixture();
    let verified = verify_pack_blake3(&pack_bytes).expect("valid VGPK v1 fixture");
    assert_eq!(verified, expected_header);

    // Version 0 -> webvg_pack_unsupported_version.
    let mut v0 = pack_bytes.clone();
    v0[4..8].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        parse_pack_header(&v0).expect_err("v0").code(),
        WEBVG_CODE_PACK_UNSUPPORTED_VERSION
    );

    // Version 2 -> webvg_pack_newer_version.
    let mut v2 = pack_bytes.clone();
    v2[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        parse_pack_header(&v2).expect_err("v2").code(),
        WEBVG_CODE_PACK_NEWER_VERSION
    );

    // Corrupted payload byte -> webvg_pack_hash.
    let mut bad_hash = pack_bytes.clone();
    let last = bad_hash.len() - 1;
    bad_hash[last] ^= 0x01;
    assert_eq!(
        verify_pack_blake3(&bad_hash).expect_err("bad hash").code(),
        WEBVG_CODE_PACK_HASH
    );

    // Truncated VGPG payload -> webvg_page_truncated; bad VMZ8 magic -> webvg_page_symbol.
    let entry0 = expected_entries[0];
    let start = entry0.payload_file_offset as usize;
    let end = start + entry0.payload_length as usize;
    let raw_page = &pack_bytes[start..end];
    assert_eq!(
        parse_page_payload(&entry0, &raw_page[..16])
            .expect_err("short header")
            .code(),
        WEBVG_CODE_PAGE_TRUNCATED
    );
    let mut bad_vmz8 = raw_page.to_vec();
    bad_vmz8[WEBVG_PAGE_HEADER_BYTES] ^= 0xFF;
    assert_eq!(
        parse_page_payload(&entry0, &bad_vmz8)
            .expect_err("bad VMZ8")
            .code(),
        WEBVG_CODE_PAGE_SYMBOL
    );

    // End-to-end streaming pipeline (HTTP 206 index + coalesced page fetch + decode + arena).
    let mut pipeline = WebvgStreamPipeline::open(InMemoryRangeSource::partial_206(pack_bytes), true, 16)
        .expect("open pipeline");
    assert_eq!(pipeline.directory(), expected_entries.as_slice());
    let queued_count = pipeline
        .request_pages(&[10, 20, 30], b"cb")
        .expect("fetch 3 pages");
    assert_eq!(queued_count, 3);

    let decoder = RecordingFixtureDecoder::new();
    let protected = WebvgProtectedSet::from_pages([10, 20, 30]);
    let (turn, inserts) = pipeline
        .step_decode_and_commit(&decoder, 0, &protected)
        .expect("decode and commit all 3 pages in one isolated turn");
    assert_eq!(turn.decoded.len(), 3);
    assert_eq!(inserts.len(), 3);
    assert_eq!(pipeline.arena().stats().resident_pages, 3);
    // 512 -> 1 slot, 4096 -> 1 slot, 4097 -> 2 slots => 4 slots used.
    assert_eq!(pipeline.arena().stats().used_slots, 4);
    assert_eq!(pipeline.arena().protected_drops(), 0);

    // COOP / COEP header constants match spec 147 § 4.2 and § 4.4 (no credentialless).
    assert_eq!(WEBVG_COOP_HEADER, ("Cross-Origin-Opener-Policy", "same-origin"));
    assert_eq!(
        WEBVG_COEP_HEADER,
        ("Cross-Origin-Embedder-Policy", "require-corp")
    );
}

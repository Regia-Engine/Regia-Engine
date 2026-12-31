// SPDX-License-Identifier: MPL-2.0
//! Small edits to a glTF 2.0 source file (`.gltf` or `.glb`) that keep everything else in it.
//!
//! The file is held as its JSON document plus the GLB chunks (glTF 2.0 specification, § 4.4), so
//! extensions, `extras` and accessors this editor does not know survive an edit. JSON object keys
//! are written in alphabetical order. New vertex data goes into the GLB binary chunk, or into a
//! `data:` URI buffer of a `.gltf`, so one edit always writes one file.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

const GLB_MAGIC: &[u8; 4] = b"glTF";
const CHUNK_JSON: u32 = 0x4E4F_534A;
const CHUNK_BIN: u32 = 0x004E_4942;
/// `componentType` of unsigned bytes.
const UNSIGNED_BYTE: u64 = 5121;
/// `bufferView.target` of vertex attributes.
const ARRAY_BUFFER: u64 = 34962;
/// The buffer URI prefix written for data stored inside a `.gltf`.
const BUFFER_URI: &str = "data:application/octet-stream;base64,";
/// The image URI prefix written for a PNG stored inside a `.gltf`.
const PNG_URI: &str = "data:image/png;base64,";

/// Standard base64 (RFC 4648 § 4) with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = chunk
            .iter()
            .enumerate()
            .fold(0u32, |word, (i, &byte)| word | u32::from(byte) << (16 - 8 * i));
        for digit in 0..4 {
            if digit <= chunk.len() {
                out.push(char::from(ALPHABET[(word >> (18 - 6 * digit) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn pad4(bytes: &mut Vec<u8>, with: u8) {
    bytes.resize(bytes.len().next_multiple_of(4), with);
}

/// The unsigned integer at `key`, if it has one.
fn index_at(value: &Value, key: &str) -> Option<usize> {
    value.get(key)?.as_u64().and_then(|n| usize::try_from(n).ok())
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(word.try_into().ok()?))
}

/// The binary container of a `.glb`.
struct Glb {
    has_bin: bool,
    /// Chunks after the binary one, kept as they are.
    extra: Vec<(u32, Vec<u8>)>,
}

/// Where an image's bytes are stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ImageHome {
    /// A separate file, as the document's URI names it.
    File(String),
    /// Inside the glTF file (a buffer view or a `data:` URI).
    Embedded,
}

/// A byte range of a buffer that the document refers to.
struct Range {
    /// JSON pointer of the object with `buffer`, `byteOffset` and `byteLength`.
    pointer: String,
    buffer: usize,
    start: usize,
    len: usize,
}

/// A glTF source file open for editing.
pub(crate) struct GltfPatch {
    json: Value,
    glb: Option<Glb>,
    /// Decoded buffers, written back by [`Self::encode`].
    buffers: BTreeMap<usize, Vec<u8>>,
    /// The `data:` buffer this edit appends new vertex data to.
    added_buffer: Option<usize>,
    /// How often primitives use each accessor, counted before the first edit.
    accessor_uses: HashMap<usize, usize>,
}

impl GltfPatch {
    /// Reads a `.gltf` or `.glb` file's bytes.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut buffers = BTreeMap::new();
        let (json, glb) = if bytes.starts_with(GLB_MAGIC) {
            if read_u32(bytes, 4) != Some(2) {
                return Err("the .glb container is not version 2".into());
            }
            let mut chunks = Vec::new();
            let mut at = 12usize;
            while at < bytes.len() {
                let (Some(len), Some(kind)) = (read_u32(bytes, at), read_u32(bytes, at + 4)) else {
                    return Err("the .glb container ends inside a chunk header".into());
                };
                let end = (at + 8).saturating_add(len as usize);
                let data = bytes
                    .get(at + 8..end)
                    .ok_or("the .glb container ends inside a chunk")?;
                chunks.push((kind, data));
                at = end;
            }
            let mut chunks = chunks.into_iter().peekable();
            let json = match chunks.next() {
                Some((CHUNK_JSON, data)) => data,
                _ => return Err("the .glb container has no JSON chunk".into()),
            };
            let bin = chunks.next_if(|(kind, _)| *kind == CHUNK_BIN);
            if let Some((_, data)) = bin {
                buffers.insert(0, data.to_vec());
            }
            let extra = chunks.map(|(kind, data)| (kind, data.to_vec())).collect();
            let glb = Glb {
                has_bin: bin.is_some(),
                extra,
            };
            (json, Some(glb))
        } else {
            (bytes, None)
        };
        let json: Value = serde_json::from_slice(json).map_err(|err| format!("the glTF JSON: {err}"))?;
        if !json.is_object() {
            return Err("the glTF JSON is not an object".into());
        }
        let mut patch = Self {
            json,
            glb,
            buffers,
            added_buffer: None,
            accessor_uses: HashMap::new(),
        };
        // The binary chunk may be padded past the buffer's length.
        if let (Some(bin), Some(len)) = (
            patch.buffers.get_mut(&0),
            patch
                .json
                .pointer("/buffers/0")
                .and_then(|b| index_at(b, "byteLength")),
        ) {
            bin.truncate(len);
        }
        patch.count_accessor_uses();
        Ok(patch)
    }

    fn count_accessor_uses(&mut self) {
        let mut uses = HashMap::new();
        let mut count = |value: &Value| {
            if let Some(index) = value.as_u64().and_then(|n| usize::try_from(n).ok()) {
                *uses.entry(index).or_insert(0) += 1;
            }
        };
        for mesh in self.list("meshes") {
            for primitive in mesh
                .get("primitives")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(indices) = primitive.get("indices") {
                    count(indices);
                }
                let targets = primitive.get("targets").and_then(Value::as_array);
                for attributes in primitive
                    .get("attributes")
                    .into_iter()
                    .chain(targets.into_iter().flatten())
                {
                    attributes
                        .as_object()
                        .into_iter()
                        .flat_map(Map::values)
                        .for_each(&mut count);
                }
            }
        }
        self.accessor_uses = uses;
    }

    fn list(&self, key: &str) -> &[Value] {
        self.json
            .get(key)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    fn list_mut(&mut self, key: &str) -> Result<&mut Vec<Value>, String> {
        self.json
            .as_object_mut()
            .and_then(|root| root.entry(key).or_insert_with(|| json!([])).as_array_mut())
            .ok_or_else(|| format!("the glTF's `{key}` is not an array"))
    }

    /// Whether buffer `index` is the `.glb`'s binary chunk.
    fn is_bin(&self, index: usize) -> bool {
        index == 0
            && self.glb.as_ref().is_some_and(|glb| glb.has_bin)
            && self
                .list("buffers")
                .first()
                .is_some_and(|b| b.get("uri").is_none())
    }

    /// The bytes of a buffer stored in this file; an error when they are in another file.
    fn buffer_mut(&mut self, index: usize) -> Result<&mut Vec<u8>, String> {
        if !self.is_bin(index) && !self.buffers.contains_key(&index) {
            let uri = self
                .list("buffers")
                .get(index)
                .and_then(|buffer| buffer.get("uri"))
                .and_then(Value::as_str)
                .filter(|uri| uri.starts_with("data:"))
                .ok_or("the data is stored in a separate .bin file")?;
            let bytes = regia_asset_pipeline::data_uri_bytes(uri).map_err(|err| err.to_string())?;
            self.buffers.insert(index, bytes);
        }
        self.buffers
            .get_mut(&index)
            .ok_or_else(|| format!("the glTF has no buffer {index}"))
    }

    /// Every buffer range the document names: buffer views, and the compressed ranges their
    /// extensions name.
    fn ranges(&self) -> Vec<Range> {
        let mut out = Vec::new();
        let mut push = |pointer: String, value: &Value| {
            if let (Some(buffer), Some(len)) = (index_at(value, "buffer"), index_at(value, "byteLength")) {
                out.push(Range {
                    pointer,
                    buffer,
                    start: index_at(value, "byteOffset").unwrap_or(0),
                    len,
                });
            }
        };
        for (index, view) in self.list("bufferViews").iter().enumerate() {
            push(format!("/bufferViews/{index}"), view);
            for (name, extension) in view
                .get("extensions")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                let name = name.replace('~', "~0").replace('/', "~1");
                push(format!("/bufferViews/{index}/extensions/{name}"), extension);
            }
        }
        out
    }

    /// The vertex count of a primitive.
    pub(crate) fn vertex_count(&self, mesh: usize, primitive: usize) -> Option<usize> {
        let primitive = self.primitive(mesh, primitive)?;
        let positions = index_at(primitive.get("attributes")?, "POSITION")?;
        index_at(self.list("accessors").get(positions)?, "count")
    }

    fn primitive(&self, mesh: usize, primitive: usize) -> Option<&Value> {
        self.list("meshes").get(mesh)?.get("primitives")?.get(primitive)
    }

    /// Writes `colors` (RGBA bytes, red lowest) as the primitive's `COLOR_0`: normalized unsigned
    /// bytes, linear as glTF defines vertex colors.
    ///
    /// An accessor of that layout that nothing else uses is overwritten in place, so painting a
    /// file again does not grow it; otherwise a new accessor is added.
    pub(crate) fn set_vertex_colors(
        &mut self,
        mesh: usize,
        primitive: usize,
        colors: &[u32],
    ) -> Result<(), String> {
        let entry = self
            .primitive(mesh, primitive)
            .ok_or_else(|| format!("the glTF has no primitive {primitive} in mesh {mesh}"))?;
        if entry
            .get("extensions")
            .is_some_and(|extensions| extensions.get("KHR_draco_mesh_compression").is_some())
        {
            return Err("its vertices are Draco compressed (KHR_draco_mesh_compression)".into());
        }
        if self.vertex_count(mesh, primitive) != Some(colors.len()) {
            return Err(format!(
                "primitive {primitive} of mesh {mesh} does not have the {} painted vertices",
                colors.len()
            ));
        }
        let bytes: Vec<u8> = colors.iter().flat_map(|color| color.to_le_bytes()).collect();
        if let Some((buffer, start)) = self.own_color_range(mesh, primitive, colors.len()) {
            let data = self.buffer_mut(buffer)?;
            if let Some(slot) = data.get_mut(start..start + bytes.len()) {
                slot.copy_from_slice(&bytes);
                return Ok(());
            }
        }
        let buffer = self.append_buffer()?;
        let data = self.buffer_mut(buffer)?;
        pad4(data, 0);
        let start = data.len();
        data.extend_from_slice(&bytes);
        let views = self.list_mut("bufferViews")?;
        let view = views.len();
        views.push(json!({
            "buffer": buffer,
            "byteOffset": start,
            "byteLength": bytes.len(),
            "target": ARRAY_BUFFER,
        }));
        let accessors = self.list_mut("accessors")?;
        let accessor = accessors.len();
        accessors.push(json!({
            "bufferView": view,
            "componentType": UNSIGNED_BYTE,
            "normalized": true,
            "count": colors.len(),
            "type": "VEC4",
        }));
        self.json
            .pointer_mut(&format!("/meshes/{mesh}/primitives/{primitive}/attributes"))
            .and_then(Value::as_object_mut)
            .ok_or("the primitive has no attributes")?
            .insert("COLOR_0".into(), json!(accessor));
        Ok(())
    }

    /// The buffer and offset of the primitive's `COLOR_0` when it has the written layout, is
    /// stored in this file and is used by nothing else.
    fn own_color_range(&self, mesh: usize, primitive: usize, count: usize) -> Option<(usize, usize)> {
        let index = index_at(self.primitive(mesh, primitive)?.get("attributes")?, "COLOR_0")?;
        let accessor = self.list("accessors").get(index)?;
        let layout = accessor.get("componentType").and_then(Value::as_u64) == Some(UNSIGNED_BYTE)
            && accessor.get("normalized").and_then(Value::as_bool) == Some(true)
            && accessor.get("type").and_then(Value::as_str) == Some("VEC4")
            && accessor.get("sparse").is_none()
            && index_at(accessor, "count") == Some(count);
        if !layout || self.accessor_uses.get(&index) != Some(&1) {
            return None;
        }
        let view_index = index_at(accessor, "bufferView")?;
        let shared = self
            .list("accessors")
            .iter()
            .chain(self.list("images"))
            .filter(|user| index_at(user, "bufferView") == Some(view_index))
            .count()
            != 1;
        let view = self.list("bufferViews").get(view_index)?;
        let stride = index_at(view, "byteStride").unwrap_or(4);
        if shared || stride != 4 || view.get("extensions").is_some() {
            return None;
        }
        let buffer = index_at(view, "buffer")?;
        let view_start = index_at(view, "byteOffset").unwrap_or(0);
        let offset = index_at(accessor, "byteOffset").unwrap_or(0);
        let len = index_at(view, "byteLength")?;
        let bytes = count.checked_mul(4)?;
        if offset.checked_add(bytes)? > len {
            return None;
        }
        let overlaps = self
            .ranges()
            .iter()
            .filter(|range| {
                range.buffer == buffer
                    && range.start < view_start.saturating_add(len)
                    && view_start < range.start.saturating_add(range.len)
            })
            .count();
        let in_file = self.is_bin(buffer)
            || self
                .list("buffers")
                .get(buffer)?
                .get("uri")
                .and_then(Value::as_str)
                .is_some_and(|uri| uri.starts_with("data:"));
        (overlaps == 1 && in_file).then_some((buffer, view_start.checked_add(offset)?))
    }

    /// The buffer new vertex data goes to: the binary chunk, or one new `data:` buffer.
    fn append_buffer(&mut self) -> Result<usize, String> {
        if self.is_bin(0) {
            return Ok(0);
        }
        if let Some(index) = self.added_buffer {
            return Ok(index);
        }
        // Buffer 0 without a URI is the binary chunk, so a `.glb` without buffers gets one.
        let as_bin = self.list("buffers").is_empty() && self.glb.is_some();
        let buffer = if as_bin {
            json!({ "byteLength": 0 })
        } else {
            json!({ "byteLength": 0, "uri": BUFFER_URI })
        };
        let buffers = self.list_mut("buffers")?;
        let index = buffers.len();
        buffers.push(buffer);
        if as_bin && let Some(glb) = &mut self.glb {
            glb.has_bin = true;
        }
        self.buffers.insert(index, Vec::new());
        self.added_buffer = Some(index);
        Ok(index)
    }

    /// Checks that material `index` places its base color texture with the first texture
    /// coordinates as they are, which is how the engine draws it.
    pub(crate) fn base_color_mapping(&self, index: usize) -> Result<(), String> {
        let info = self
            .list("materials")
            .get(index)
            .and_then(|material| material.pointer("/pbrMetallicRoughness/baseColorTexture"));
        let Some(info) = info else {
            return Ok(());
        };
        if index_at(info, "texCoord").unwrap_or(0) != 0 {
            return Err(format!(
                "material {index} maps its base color with a second set of texture coordinates"
            ));
        }
        if info.pointer("/extensions/KHR_texture_transform").is_some() {
            return Err(format!(
                "material {index} moves its base color texture with KHR_texture_transform"
            ));
        }
        Ok(())
    }

    /// Where image `index` is stored.
    pub(crate) fn image_home(&self, index: usize) -> Result<ImageHome, String> {
        let image = self
            .list("images")
            .get(index)
            .ok_or_else(|| format!("the glTF has no image {index}"))?;
        Ok(match image.get("uri").and_then(Value::as_str) {
            Some(uri) if !uri.starts_with("data:") => ImageHome::File(uri.to_string()),
            _ => ImageHome::Embedded,
        })
    }

    /// The encoded bytes of an embedded image.
    pub(crate) fn image_bytes(&mut self, index: usize) -> Result<Vec<u8>, String> {
        let image = self
            .list("images")
            .get(index)
            .ok_or_else(|| format!("the glTF has no image {index}"))?;
        if let Some(uri) = image.get("uri").and_then(Value::as_str) {
            return regia_asset_pipeline::data_uri_bytes(uri).map_err(|err| err.to_string());
        }
        let view = index_at(image, "bufferView")
            .and_then(|view| self.list("bufferViews").get(view))
            .ok_or_else(|| format!("image {index} has no data"))?;
        let buffer = index_at(view, "buffer").ok_or("the image's buffer view has no buffer")?;
        let start = index_at(view, "byteOffset").unwrap_or(0);
        let len = index_at(view, "byteLength").unwrap_or(0);
        self.buffer_mut(buffer)?
            .get(start..start.saturating_add(len))
            .map(<[u8]>::to_vec)
            .ok_or_else(|| format!("image {index} lies outside its buffer"))
    }

    /// Replaces an embedded image with `png`. Data after it in the same buffer moves, and the
    /// ranges that name it follow.
    pub(crate) fn set_image_png(&mut self, index: usize, png: &[u8]) -> Result<(), String> {
        let image = self
            .list("images")
            .get(index)
            .ok_or_else(|| format!("the glTF has no image {index}"))?;
        if image.get("uri").is_some() {
            let image = self
                .list_mut("images")?
                .get_mut(index)
                .and_then(Value::as_object_mut);
            if let Some(image) = image {
                image.insert("uri".into(), json!(format!("{PNG_URI}{}", base64(png))));
                if image.contains_key("mimeType") {
                    image.insert("mimeType".into(), json!("image/png"));
                }
            }
            return Ok(());
        }
        let view = index_at(image, "bufferView").ok_or_else(|| format!("image {index} has no data"))?;
        if self
            .list("accessors")
            .iter()
            .any(|accessor| index_at(accessor, "bufferView") == Some(view))
        {
            return Err(format!("image {index} shares its bytes with vertex data"));
        }
        self.replace_view(view, png)?;
        for image in self.list_mut("images")? {
            if index_at(image, "bufferView") == Some(view)
                && let Some(image) = image.as_object_mut()
            {
                image.insert("mimeType".into(), json!("image/png"));
            }
        }
        Ok(())
    }

    /// Gives buffer view `view` new contents of any length.
    fn replace_view(&mut self, view: usize, bytes: &[u8]) -> Result<(), String> {
        let pointer = format!("/bufferViews/{view}");
        let ranges = self.ranges();
        let own = ranges
            .iter()
            .find(|range| range.pointer == pointer)
            .ok_or_else(|| format!("buffer view {view} has no range"))?;
        let (buffer, start, end) = (own.buffer, own.start, own.start.saturating_add(own.len));
        let others: Vec<&Range> = ranges
            .iter()
            .filter(|range| range.buffer == buffer && range.pointer != pointer)
            .collect();
        if others
            .iter()
            .any(|range| range.start < end && start < range.start.saturating_add(range.len))
        {
            return Err(format!("buffer view {view} overlaps other data"));
        }
        let data = self.buffer_mut(buffer)?;
        if end > data.len() {
            return Err(format!("buffer view {view} lies outside its buffer"));
        }
        // The gap up to the next range is replaced too, so repeated edits do not collect padding.
        // The next range moves by a multiple of four: accessor components are at most four bytes.
        let next = others
            .iter()
            .map(|range| range.start)
            .filter(|&at| at >= end)
            .min();
        let old_end = next.unwrap_or(data.len());
        let mut replacement = bytes.to_vec();
        if next.is_some() {
            while (start + replacement.len()) % 4 != old_end % 4 {
                replacement.push(0);
            }
        }
        let new_end = start + replacement.len();
        data.splice(start..old_end, replacement);
        for range in &others {
            if range.start >= end
                && let Some(moved) = self
                    .json
                    .pointer_mut(&range.pointer)
                    .and_then(Value::as_object_mut)
            {
                moved.insert("byteOffset".into(), json!(range.start - old_end + new_end));
            }
        }
        if let Some(own) = self.json.pointer_mut(&pointer).and_then(Value::as_object_mut) {
            own.insert("byteLength".into(), json!(bytes.len()));
        }
        Ok(())
    }

    /// The edited file.
    pub(crate) fn encode(&mut self) -> Result<Vec<u8>, String> {
        for (index, bytes) in &self.buffers {
            let Some(buffer) = self
                .json
                .get_mut("buffers")
                .and_then(|buffers| buffers.get_mut(*index))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            buffer.insert("byteLength".into(), json!(bytes.len()));
            if buffer.contains_key("uri") {
                buffer.insert("uri".into(), json!(format!("{BUFFER_URI}{}", base64(bytes))));
            }
        }
        let Some(glb) = &self.glb else {
            let mut text = serde_json::to_vec_pretty(&self.json).map_err(|err| err.to_string())?;
            text.push(b'\n');
            return Ok(text);
        };
        let mut text = serde_json::to_vec(&self.json).map_err(|err| err.to_string())?;
        pad4(&mut text, b' ');
        let mut chunks = vec![(CHUNK_JSON, text)];
        if glb.has_bin {
            let mut bin = self.buffers.get(&0).cloned().unwrap_or_default();
            pad4(&mut bin, 0);
            chunks.push((CHUNK_BIN, bin));
        }
        chunks.extend(glb.extra.iter().cloned());
        let length = |len: usize| u32::try_from(len).map_err(|_| "the .glb would pass 4 GiB".to_string());
        let total = 12 + chunks.iter().map(|(_, data)| 8 + data.len()).sum::<usize>();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(GLB_MAGIC);
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&length(total)?.to_le_bytes());
        for (kind, data) in &chunks {
            out.extend_from_slice(&length(data.len())?.to_le_bytes());
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(data);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glb(doc: &Value, bin: &[u8]) -> Vec<u8> {
        let mut patch = GltfPatch {
            json: doc.clone(),
            glb: Some(Glb {
                has_bin: true,
                extra: vec![(0x5858_5858, vec![1, 2, 3, 4])],
            }),
            buffers: BTreeMap::from([(0, bin.to_vec())]),
            added_buffer: None,
            accessor_uses: HashMap::new(),
        };
        patch.encode().expect("writes")
    }

    /// Positions of three vertices, an image, then more vertex data behind the image.
    fn document() -> (Value, Vec<u8>) {
        let mut bin = vec![7u8; 36];
        bin.extend([9u8; 5]);
        bin.extend([0u8; 3]);
        bin.extend([3u8; 12]);
        let doc = json!({
            "asset": {"version": "2.0"},
            "extras": {"kept": [1.5, "x"]},
            "buffers": [{"byteLength": bin.len()}],
            "bufferViews": [
                {"buffer": 0, "byteLength": 36},
                {"buffer": 0, "byteOffset": 36, "byteLength": 5},
                {"buffer": 0, "byteOffset": 44, "byteLength": 12},
            ],
            "accessors": [
                {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"},
                {"bufferView": 2, "componentType": 5125, "count": 3, "type": "SCALAR"},
            ],
            "images": [{"bufferView": 1, "mimeType": "image/jpeg"}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
        });
        (doc, bin)
    }

    #[test]
    fn kib_vertex_paint_persistence_base64_matches_the_rfc_vectors() {
        for (bytes, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(bytes.as_bytes()), text);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn kib_vertex_paint_persistence_repainting_a_file_does_not_grow_it() {
        let (doc, bin) = document();
        for original in [glb(&doc, &bin), {
            let mut text = doc.clone();
            text["buffers"][0]["uri"] = json!(format!("{BUFFER_URI}{}", base64(&bin)));
            serde_json::to_vec(&text).expect("json")
        }] {
            let mut patch = GltfPatch::parse(&original).expect("parses");
            patch.set_vertex_colors(0, 0, &[1, 2, 3]).expect("colors");
            let first = patch.encode().expect("writes");
            let mut patch = GltfPatch::parse(&first).expect("parses again");
            assert_eq!(patch.json["extras"], doc["extras"]);
            patch.set_vertex_colors(0, 0, &[4, 5, 6]).expect("colors again");
            let second = patch.encode().expect("writes again");
            assert_eq!(first.len(), second.len());
            let mut patch = GltfPatch::parse(&second).expect("parses the repainted file");
            assert_eq!(patch.list("accessors").len(), 3, "one accessor was added");
            let view = patch.list("bufferViews")[3].clone();
            let start = index_at(&view, "byteOffset").expect("offset");
            let buffer = index_at(&view, "buffer").expect("buffer");
            let data = patch.buffer_mut(buffer).expect("data");
            assert_eq!(data[start..start + 12], [4, 0, 0, 0, 5, 0, 0, 0, 6, 0, 0, 0]);
        }
    }

    #[test]
    fn kib_vertex_paint_persistence_a_shared_color_accessor_is_not_overwritten() {
        let (mut doc, bin) = document();
        doc["accessors"] = json!([
            {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"},
            {"bufferView": 2, "componentType": 5121, "normalized": true, "count": 3, "type": "VEC4"},
        ]);
        let primitive = json!({"attributes": {"POSITION": 0, "COLOR_0": 1}});
        doc["meshes"] = json!([{"primitives": [primitive.clone(), primitive]}]);
        let mut patch = GltfPatch::parse(&glb(&doc, &bin)).expect("parses");
        patch.set_vertex_colors(0, 1, &[4, 5, 6]).expect("colors");
        assert_eq!(
            patch.json["meshes"][0]["primitives"][0]["attributes"]["COLOR_0"],
            1
        );
        assert_eq!(
            patch.json["meshes"][0]["primitives"][1]["attributes"]["COLOR_0"],
            2
        );
        assert_eq!(patch.buffer_mut(0).expect("bin")[44..56], [3u8; 12]);
    }

    #[test]
    fn kib_vertex_paint_persistence_replacing_an_image_moves_the_data_behind_it() {
        let (doc, bin) = document();
        let original = glb(&doc, &bin);
        let mut patch = GltfPatch::parse(&original).expect("parses");
        assert_eq!(patch.image_home(0), Ok(ImageHome::Embedded));
        assert_eq!(patch.image_bytes(0), Ok(vec![9; 5]));
        let mut bytes = original.clone();
        for len in [18usize, 2, 5] {
            patch.set_image_png(0, &vec![8; len]).expect("replaces");
            bytes = patch.encode().expect("writes");
            patch = GltfPatch::parse(&bytes).expect("parses again");
            assert_eq!(patch.image_bytes(0), Ok(vec![8; len]));
            assert_eq!(patch.json["images"][0]["mimeType"], "image/png");
            let start = index_at(&patch.json["bufferViews"][2], "byteOffset").expect("offset");
            assert_eq!(start % 4, 0, "the vertex data stays aligned");
            let data = patch.buffer_mut(0).expect("bin");
            assert_eq!(data[..36], [7u8; 36]);
            assert_eq!(data[start..start + 12], [3u8; 12]);
        }
        assert!(
            bytes.windows(4).any(|w| w == 0x5858_5858u32.to_le_bytes()),
            "a chunk this editor does not know is kept"
        );
    }

    #[test]
    fn kib_vertex_paint_persistence_malformed_files_are_refused() {
        let (doc, bin) = document();
        let whole = glb(&doc, &bin);
        for cut in [5, 14, 30, whole.len() - 2] {
            assert!(GltfPatch::parse(&whole[..cut]).is_err(), "cut at {cut}");
        }
        assert!(GltfPatch::parse(b"[]").is_err());
        let mut overlapping = doc.clone();
        overlapping["bufferViews"][2]["byteOffset"] = json!(40);
        let mut patch = GltfPatch::parse(&glb(&overlapping, &bin)).expect("parses");
        assert!(
            patch.set_image_png(0, &[1]).is_err(),
            "overlapping data is not moved"
        );
        let mut external = doc.clone();
        external["buffers"][0]["uri"] = json!("mesh.bin");
        let text = serde_json::to_vec(&external).expect("json");
        let mut patch = GltfPatch::parse(&text).expect("parses");
        assert!(
            patch.set_image_png(0, &[1]).is_err(),
            "a separate .bin is not rewritten"
        );
        assert!(
            patch.set_vertex_colors(0, 0, &[1, 2]).is_err(),
            "wrong vertex count"
        );
        assert!(patch.set_vertex_colors(3, 0, &[1, 2, 3]).is_err(), "no such mesh");
    }
}

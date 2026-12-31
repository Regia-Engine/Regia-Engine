// SPDX-License-Identifier: MPL-2.0
//! Meaning search (AI-03, ADR-13135): describe an asset in words ("a huge rock", "something to
//! light a room") and get the project's assets ranked by how close their meaning is, not only by
//! the letters they share with the query.
//!
//! It is off until the user turns it on (the preference [`ENABLED_PREF`]); then it is a provider
//! of universal search (`d:` limits a query to it, `crate::universal_search`) and the agent method
//! `editor.meaning_search` (`book/agents/meaning-search.md`).
//!
//! The provider is chosen by [`PROVIDER_PREF`], which only the owner sets (`editor.prefs_set`
//! refuses it). The built-in provider `local` runs inside the editor process and sends nothing
//! anywhere: an asset's description is the words of its project path and its asset type, and the
//! model is a hashed feature vector of three kinds of features:
//!
//! - its words, lightly stemmed (`stones` and `stone` are one word);
//! - the concepts those words belong to, from a built-in vocabulary of game-asset words
//!   ([`concepts_of`]: `boulder`, `stone` and `pebble` all carry the concept `rock`), which is
//!   what lets a query match an asset that shares no word with it;
//! - the letter trigrams of each word at a low weight, so a misspelling or a word form the
//!   stemmer misses still scores a little.
//!
//! Each feature is hashed (32-bit FNV-1a) to an index of a sparse vector; vectors have unit
//! length, so the similarity of a query and an asset is their dot product (the cosine), from 0 to
//! 1. A hit needs at least [`MIN_SIMILARITY`]; its score is the similarity times 1000.
//!
//! An asset's authored tags (`config/asset_tags.ron`, read by the content index's facts worker,
//! never in a frame) join its description at [`TAG_WEIGHT`] once the index has them.
//!
//! The provider `command` (ADR-13623) runs the program the owner names in [`COMMAND_PREF`] on a
//! worker thread, one process per batch of at most [`BATCH`] texts: the request
//! `{ "protocol": "regia.meaning/1", "kind": "query" | "assets", "texts": [...] }` goes to its
//! standard input, and its standard output answers `{ "vectors": [[f32, ...], ...] }`, one vector
//! per text, every vector of one length (at most [`MAX_DIMENSIONS`]), every value finite. Nothing
//! runs until the maintainers pick that provider and names the program.
//!
//! Work is bounded: universal search examines assets under its per-frame budget, and an asset whose
//! vector is not cached yet counts as [`EMBED_STEPS`] steps (the `command` provider's vectors come
//! from its worker, so a frame only looks them up and waits for the ones not made yet). Vectors
//! are cached in [`MeaningCache`] by path and the fingerprint of the asset's authored tags (a
//! vector depends only on those and the model), at most [`MAX_CACHED`] of them.

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use regia_agent::protocol::{INTERNAL_ERROR, INVALID_PARAMS, RpcError, UNSUPPORTED};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::asset_search::AssetFacts;
use crate::content_index::{ContentIndex, IndexedAsset};
use crate::viewport_agent::Handler;

/// The preference that turns meaning search on (off by default).
pub const ENABLED_PREF: &str = "search.meaning.enabled";
/// The preference that names the provider; the owner's only.
pub const PROVIDER_PREF: &str = "search.meaning.provider";
/// The built-in provider: runs in the editor, sends nothing.
pub const LOCAL_PROVIDER: &str = "local";
/// The user-configured provider: the program in [`COMMAND_PREF`] makes the vectors.
pub const COMMAND_PROVIDER: &str = "command";
/// The providers [`PROVIDER_PREF`] accepts.
pub const PROVIDER_CHOICES: &[&str] = &[LOCAL_PROVIDER, COMMAND_PROVIDER];
/// The preference that holds the `command` provider's program and arguments; the owner's only.
pub const COMMAND_PREF: &str = "search.meaning.command";
/// The `protocol` field of a request to the `command` provider.
pub const PROTOCOL: &str = "regia.meaning/1";
/// Texts in one request to the `command` provider.
pub const BATCH: usize = 32;
/// The longest vector the `command` provider may answer.
pub const MAX_DIMENSIONS: usize = 4096;
/// The model id of the built-in provider (bumped when its vectors change, so caches refill).
pub const LOCAL_MODEL: &str = "local-1";
/// The least similarity (cosine, 0 to 1) a hit needs.
pub const MIN_SIMILARITY: f32 = 0.12;
/// Universal search steps an asset costs when its vector is computed rather than cached.
pub const EMBED_STEPS: usize = 4;
/// Vectors a [`MeaningCache`] keeps; past this it starts over.
pub const MAX_CACHED: usize = 200_000;

/// Weight of an authored tag value's words in an asset's description.
pub const TAG_WEIGHT: f32 = 1.0;
/// The most bytes read from one answer of the `command` provider.
const MAX_ANSWER_BYTES: u64 = 64 << 20;
/// How long one request to the `command` provider may take before the process is stopped.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest `editor.meaning_search { wait: true }` blocks for the `command` provider.
const WAIT_CAP: Duration = Duration::from_secs(30);
/// Weight of a word feature.
const WORD_WEIGHT: f32 = 1.0;
/// Weight of a concept feature.
const CONCEPT_WEIGHT: f32 = 1.0;
/// Weight of one letter trigram.
const GRAM_WEIGHT: f32 = 0.25;
/// Weight of the words of an asset's folders.
const FOLDER_WEIGHT: f32 = 0.5;
/// Weight of the words of an asset's file suffix.
const SUFFIX_WEIGHT: f32 = 0.3;
/// Longest query an agent may send, bytes.
const MAX_QUERY_BYTES: usize = 1024;
/// Hits `editor.meaning_search` returns at most.
const MAX_LIMIT: u64 = 200;

/// Words a description carries that say nothing about the asset.
const STOP_WORDS: &str = "a an and any are as at be by can for from give has have in into is it its kind like look \
    looking looks me my need of on one or our show some something sort that the thing this to \
    use used very want what where which with you";

/// Suffix words that carry no meaning (the asset type stands for the suffix).
const SUFFIX_NOISE: &[&str] = &["ron"];

/// The built-in concept vocabulary: a concept and the words that carry it. Words are written as
/// a person types them; lookups stem both sides.
const CONCEPTS: &[(&str, &str)] = &[
    (
        "rock",
        "rock stone boulder pebble cliff rubble gravel cobble cobblestone crag rocky stony slab",
    ),
    (
        "tree",
        "tree pine oak birch fir spruce palm willow maple trunk conifer forest stump",
    ),
    (
        "plant",
        "plant bush shrub grass fern flower weed foliage leaf leaves vine ivy moss hedge reed \
         vegetation sapling",
    ),
    ("wood", "wood wooden plank log timber lumber branch stick bark"),
    (
        "metal",
        "metal metallic iron steel copper brass bronze rust rusty chrome aluminum tin scrap",
    ),
    (
        "water",
        "water river lake sea ocean pond stream wave puddle waterfall liquid wet underwater",
    ),
    (
        "fire",
        "fire flame burn burning ember campfire torch blaze bonfire fireplace lava",
    ),
    (
        "light",
        "light lamp lantern torch candle bulb lighting glow spotlight streetlight chandelier \
         sconce illumination lit",
    ),
    (
        "building",
        "building house hut cabin tower wall castle barn shed ruin roof door window stair stairs \
         pillar column arch fence gate bridge home shack temple church",
    ),
    (
        "vehicle",
        "vehicle car truck van bus tank jeep boat ship plane aircraft helicopter bike bicycle \
         motorcycle train cart wagon wheel tire",
    ),
    (
        "weapon",
        "weapon gun rifle pistol sword axe knife bow arrow spear shotgun grenade ammo bullet \
         blade dagger launcher rocket cannon",
    ),
    (
        "character",
        "character person human man woman npc player soldier enemy hero villager body head hand \
         face hair skeleton zombie people guard humanoid",
    ),
    (
        "animal",
        "animal creature dog cat horse bird wolf bear deer fish cow sheep pig chicken rabbit \
         insect spider beast",
    ),
    (
        "furniture",
        "furniture chair table desk bed sofa couch shelf bench stool cabinet wardrobe drawer seat \
         bookshelf",
    ),
    (
        "container",
        "container crate box barrel chest bag sack bucket jar bottle pot basket bin case storage",
    ),
    (
        "ground",
        "ground terrain soil dirt mud sand earth path road floor tile pavement asphalt concrete \
         landscape field",
    ),
    (
        "sky",
        "sky cloud skybox sun moon star horizon hdri atmosphere skydome",
    ),
    ("snow", "snow ice frost frozen glacier icicle winter snowy icy"),
    ("glass", "glass crystal transparent mirror pane window"),
    (
        "fabric",
        "fabric cloth textile cotton wool leather curtain flag banner carpet rug rope tent",
    ),
    (
        "large",
        "big large huge giant tall massive enormous oversized bigger largest",
    ),
    ("small", "small little tiny mini short miniature smaller smallest"),
    (
        "damaged",
        "broken damaged destroyed ruined cracked shattered debris wreck wrecked worn old rotten \
         abandoned",
    ),
    (
        "sound",
        "sound audio sfx noise footstep impact click whoosh bang hit wav ogg flac mp3 voice",
    ),
    ("music", "music song soundtrack melody tune theme musical"),
    ("ambience", "ambient ambience background loop wind birdsong crowd"),
    (
        "image",
        "image picture photo bitmap texture png jpg jpeg tga decal sprite icon exr ktx2",
    ),
    (
        "surface_detail",
        "normal bump height displacement roughness albedo diffuse basecolor metalness occlusion \
         orm",
    ),
    ("model", "mesh model geometry prop object glb gltf"),
    ("level", "level scene world stage arena"),
    ("prefab", "prefab template preset archetype variant"),
    ("material", "material shader surface pbr matgraph matinst"),
    ("red", "red crimson scarlet maroon"),
    ("blue", "blue navy azure cyan teal"),
    ("green", "green emerald lime olive"),
    ("yellow", "yellow gold golden amber"),
    ("dark", "dark black shadow night gloomy dim"),
    ("bright", "bright white pale shiny glossy"),
    (
        "interface",
        "ui hud button menu cursor font widget panel crosshair interface healthbar",
    ),
    (
        "food",
        "food apple bread meat fruit vegetable drink cheese meal potion",
    ),
    ("tool", "tool hammer wrench shovel pickaxe saw ladder pick"),
    (
        "effect",
        "vfx particle effect spark dust smoke magic explosion blood splash trail fx",
    ),
    (
        "weather",
        "weather rain storm fog mist thunder lightning snowfall",
    ),
];

/// Lowercase words of `text`: split at every character that is not a letter or digit, between a
/// lowercase and an uppercase letter (`stoneWall`) and between letters and digits (`rock02`).
/// Words of one character and words of digits only are dropped.
#[must_use]
pub fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut prev: Option<char> = None;
    fn flush(current: &mut String, words: &mut Vec<String>) {
        if current.chars().count() > 1 && !current.chars().all(|c| c.is_ascii_digit()) {
            words.push(current.to_lowercase());
        }
        current.clear();
    }
    for c in text.chars() {
        if !c.is_alphanumeric() {
            flush(&mut current, &mut words);
            prev = None;
            continue;
        }
        if let Some(p) = prev {
            let case_turn = p.is_lowercase() && c.is_uppercase();
            let digit_turn = p.is_numeric() != c.is_numeric();
            if case_turn || digit_turn {
                flush(&mut current, &mut words);
            }
        }
        current.push(c);
        prev = Some(c);
    }
    flush(&mut current, &mut words);
    words
}

/// A light plural stemmer: `stones` → `stone`, `boxes` → `box`, `berries` → `berry`; `glass`
/// and short words stay as they are.
#[must_use]
pub fn stem(word: &str) -> String {
    if let Some(base) = word.strip_suffix("ies")
        && base.chars().count() >= 2
    {
        return format!("{base}y");
    }
    if let Some(base) = word.strip_suffix("es")
        && ["sh", "ch", "x", "ss", "zz"]
            .iter()
            .any(|end| base.ends_with(end))
    {
        return base.to_owned();
    }
    if let Some(base) = word.strip_suffix('s')
        && base.chars().count() >= 3
        && !["s", "u", "i"].iter().any(|end| base.ends_with(end))
    {
        return base.to_owned();
    }
    word.to_owned()
}

/// The concept vocabulary by stemmed word.
fn concept_table() -> &'static HashMap<String, Vec<&'static str>> {
    static TABLE: OnceLock<HashMap<String, Vec<&'static str>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: HashMap<String, Vec<&'static str>> = HashMap::new();
        for (concept, words) in CONCEPTS {
            for word in words.split_whitespace() {
                let entry = table.entry(stem(word)).or_default();
                if !entry.contains(concept) {
                    entry.push(concept);
                }
            }
        }
        table
    })
}

/// The concepts a stemmed word carries (none for a word outside the vocabulary).
#[must_use]
pub fn concepts_of(term: &str) -> &'static [&'static str] {
    concept_table().get(term).map_or(&[], Vec::as_slice)
}

/// The stemmed words of a query, stop words removed.
#[must_use]
pub fn query_terms(query: &str) -> Vec<String> {
    split_words(query)
        .into_iter()
        .filter(|w| !STOP_WORDS.split_whitespace().any(|stop| stop == w.as_str()))
        .map(|w| stem(&w))
        .collect()
}

/// An asset's description: stemmed words with weights. The file name's words weigh most, then
/// the asset type, the folders' words and the suffix's words.
#[must_use]
pub fn asset_terms(path: &str) -> Vec<(String, f32)> {
    let (folders, file) = path.rsplit_once('/').unwrap_or(("", path));
    let (name, suffix) = file.split_once('.').unwrap_or((file, ""));
    let mut terms = Vec::new();
    for word in split_words(name) {
        terms.push((stem(&word), 1.0));
    }
    let kind = crate::asset_search::asset_type(path);
    if kind != "other" {
        terms.push((kind.to_owned(), 1.0));
    }
    for word in split_words(folders) {
        terms.push((stem(&word), FOLDER_WEIGHT));
    }
    for word in split_words(suffix) {
        if !SUFFIX_NOISE.contains(&word.as_str()) {
            terms.push((stem(&word), SUFFIX_WEIGHT));
        }
    }
    terms
}

/// The authored tags of an asset's facts, `(key, value)` in key order: the automatic `ext` and
/// `folder` tags repeat the path, so they are left out.
fn authored_tags(facts: &AssetFacts) -> impl Iterator<Item = (&str, &str)> {
    facts
        .tags
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "ext" | "folder"))
        .map(|(key, value)| (key.as_str(), value.as_str()))
}

/// An asset's description with its facts: [`asset_terms`] plus the words of each authored tag
/// value at [`TAG_WEIGHT`].
#[must_use]
pub fn asset_terms_with(path: &str, facts: Option<&AssetFacts>) -> Vec<(String, f32)> {
    let mut terms = asset_terms(path);
    for (_, value) in facts.into_iter().flat_map(authored_tags) {
        for word in split_words(value) {
            terms.push((stem(&word), TAG_WEIGHT));
        }
    }
    terms
}

/// The text the `command` provider receives for an asset: its path, its asset type and its
/// authored tags (`props/boulder.glb (mesh) biome=desert`).
#[must_use]
pub fn asset_text(path: &str, facts: Option<&AssetFacts>) -> String {
    let mut text = format!("{path} ({})", crate::asset_search::asset_type(path));
    for (key, value) in facts.into_iter().flat_map(authored_tags) {
        text.push(' ');
        text.push_str(key);
        text.push('=');
        text.push_str(value);
    }
    text
}

/// 64-bit FNV-1a of `text`.
fn fnv64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The cache key of an asset: its path, plus the fingerprint of its authored tags when it has
/// any (a NUL never occurs in a path), so a tag edit makes a new vector.
#[must_use]
pub fn cache_key(path: &str, facts: Option<&AssetFacts>) -> String {
    let mut tags = String::new();
    for (key, value) in facts.into_iter().flat_map(authored_tags) {
        tags.push_str(key);
        tags.push('=');
        tags.push_str(value);
        tags.push('\n');
    }
    if tags.is_empty() {
        path.to_owned()
    } else {
        format!("{path}\u{0}{:016x}", fnv64(&tags))
    }
}

/// The cache key of a query's vector (assets never start with a NUL).
fn query_key(query: &str) -> String {
    format!("\u{0}query\u{0}{query}")
}

/// The model id of the `command` provider running `command`: a new command is a new model, so
/// the cache refills.
#[must_use]
pub fn command_model(command: &str) -> String {
    format!("command-{:016x}", fnv64(command.trim()))
}

/// 32-bit FNV-1a of a feature kind and its text.
fn feature_index(kind: u8, text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in std::iter::once(kind).chain(text.bytes()) {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// A unit-length sparse vector: `(index, value)` pairs sorted by index, no zero values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeaningVector {
    entries: Vec<(u32, f32)>,
}

impl MeaningVector {
    /// Sums the values of equal indices and scales the result to unit length (empty when every
    /// value is zero or not finite).
    #[must_use]
    pub fn from_features(mut features: Vec<(u32, f32)>) -> Self {
        features.retain(|(_, v)| v.is_finite() && *v != 0.0);
        features.sort_by_key(|(i, _)| *i);
        let mut entries: Vec<(u32, f32)> = Vec::with_capacity(features.len());
        for (index, value) in features {
            match entries.last_mut() {
                Some((last, sum)) if *last == index => *sum += value,
                _ => entries.push((index, value)),
            }
        }
        entries.retain(|(_, v)| *v != 0.0);
        let norm = entries.iter().map(|(_, v)| v * v).sum::<f32>().sqrt();
        if !(norm.is_finite() && norm > 0.0) {
            return Self::default();
        }
        for (_, v) in &mut entries {
            *v /= norm;
        }
        Self { entries }
    }

    /// A dense vector (a provider that returns plain float lists), scaled to unit length.
    #[must_use]
    pub fn from_dense(values: &[f32]) -> Self {
        Self::from_features(
            values
                .iter()
                .enumerate()
                .map(|(i, v)| (u32::try_from(i).unwrap_or(u32::MAX), *v))
                .collect(),
        )
    }

    /// The cosine similarity of two unit vectors (0 when either is empty).
    #[must_use]
    pub fn dot(&self, other: &Self) -> f32 {
        let (mut a, mut b) = (self.entries.iter().peekable(), other.entries.iter().peekable());
        let mut sum = 0.0;
        while let (Some(&&(ia, va)), Some(&&(ib, vb))) = (a.peek(), b.peek()) {
            match ia.cmp(&ib) {
                std::cmp::Ordering::Less => {
                    a.next();
                }
                std::cmp::Ordering::Greater => {
                    b.next();
                }
                std::cmp::Ordering::Equal => {
                    sum += va * vb;
                    a.next();
                    b.next();
                }
            }
        }
        sum
    }

    /// Nonzero entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether it has no entries (a description with no words).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The built-in model's vector of weighted terms.
#[must_use]
pub fn embed_terms(terms: &[(String, f32)]) -> MeaningVector {
    let mut features = Vec::with_capacity(terms.len() * 10);
    for (term, weight) in terms {
        features.push((feature_index(b'w', term), weight * WORD_WEIGHT));
        for concept in concepts_of(term) {
            features.push((feature_index(b'c', concept), weight * CONCEPT_WEIGHT));
        }
        let marked: Vec<char> = std::iter::once('^')
            .chain(term.chars())
            .chain(std::iter::once('$'))
            .collect();
        for gram in marked.windows(3) {
            let gram: String = gram.iter().collect();
            features.push((feature_index(b'g', &gram), weight * GRAM_WEIGHT));
        }
    }
    MeaningVector::from_features(features)
}

/// The built-in model's vector of a query.
#[must_use]
pub fn embed_query(query: &str) -> MeaningVector {
    let terms: Vec<(String, f32)> = query_terms(query).into_iter().map(|t| (t, 1.0)).collect();
    embed_terms(&terms)
}

/// The built-in model's vector of a project-relative asset path.
#[must_use]
pub fn embed_asset(path: &str) -> MeaningVector {
    embed_terms(&asset_terms(path))
}

/// A similarity as a hit score (0 to 1000).
#[must_use]
pub fn score(similarity: f32) -> i32 {
    (similarity.clamp(0.0, 1.0) * 1000.0).round() as i32
}

/// What a query and an asset share: stemmed words and concepts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Explanation {
    /// Words both have.
    pub terms: Vec<String>,
    /// Concepts both carry.
    pub concepts: Vec<&'static str>,
}

/// Why `path` matches `query` (empty lists: only similar spelling).
#[must_use]
pub fn explain(query: &str, path: &str) -> Explanation {
    explain_with(query, path, None)
}

/// Why `path`, with its facts, matches `query`: the words and concepts of its description
/// ([`asset_terms_with`]) it shares with the query.
#[must_use]
pub fn explain_with(query: &str, path: &str, facts: Option<&AssetFacts>) -> Explanation {
    let asset: Vec<String> = asset_terms_with(path, facts)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    let asset_concepts: HashSet<&'static str> = asset
        .iter()
        .flat_map(|t| concepts_of(t).iter().copied())
        .collect();
    let mut out = Explanation::default();
    for term in query_terms(query) {
        if asset.contains(&term) && !out.terms.contains(&term) {
            out.terms.push(term.clone());
        }
        for concept in concepts_of(&term) {
            if asset_concepts.contains(concept) && !out.concepts.contains(concept) {
                out.concepts.push(concept);
            }
        }
    }
    out
}

#[derive(Debug, Default)]
struct CacheState {
    model: String,
    vectors: HashMap<String, Arc<MeaningVector>>,
}

/// Asset vectors by [`cache_key`] for one model (a world resource; clones share the cache).
#[derive(Resource, Debug, Clone, Default)]
pub struct MeaningCache {
    state: Arc<Mutex<CacheState>>,
}

impl MeaningCache {
    /// The vector of `path` under `model`: cached, or made by `embed` and cached. Returns it and
    /// whether it was made now. A different model empties the cache first.
    pub fn vector(
        &self,
        model: &str,
        path: &str,
        embed: impl FnOnce(&str) -> MeaningVector,
    ) -> (Arc<MeaningVector>, bool) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.model != model {
                state.vectors.clear();
                model.clone_into(&mut state.model);
            }
            if let Some(found) = state.vectors.get(path) {
                return (Arc::clone(found), false);
            }
        }
        let made = Arc::new(embed(path));
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.vectors.len() >= MAX_CACHED {
            state.vectors.clear();
        }
        if state.model == model {
            state.vectors.insert(path.to_owned(), Arc::clone(&made));
        }
        (made, true)
    }

    /// The cached vector of `key` under `model`, if any.
    #[must_use]
    pub fn get(&self, model: &str, key: &str) -> Option<Arc<MeaningVector>> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.model != model {
            return None;
        }
        state.vectors.get(key).cloned()
    }

    /// Caches `vector` as the vector of `key` under `model` (a different model empties the cache
    /// first).
    pub fn insert(&self, model: &str, key: &str, vector: Arc<MeaningVector>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.model != model {
            state.vectors.clear();
            model.clone_into(&mut state.model);
        }
        if state.vectors.len() >= MAX_CACHED {
            state.vectors.clear();
        }
        state.vectors.insert(key.to_owned(), vector);
    }

    /// Vectors cached.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .vectors
            .len()
    }

    /// Whether nothing is cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The meaning search preferences of a world (off when it has no preferences).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeaningSettings {
    /// Whether meaning search is on.
    pub enabled: bool,
    /// The provider's name ([`PROVIDER_CHOICES`]).
    pub provider: String,
    /// The `command` provider's program and arguments ([`COMMAND_PREF`]).
    pub command: String,
}

impl MeaningSettings {
    /// The model id of the provider: [`LOCAL_MODEL`], [`command_model`] of the command, or `None`
    /// for a provider this build does not run or a `command` provider with no program.
    #[must_use]
    pub fn model(&self) -> Option<String> {
        match self.provider.as_str() {
            LOCAL_PROVIDER => Some(LOCAL_MODEL.to_owned()),
            COMMAND_PROVIDER if !self.args().is_empty() => Some(command_model(&self.command)),
            _ => None,
        }
    }

    /// The `command` provider's program and arguments, split like a shell line (whitespace
    /// separates, double quotes keep it).
    #[must_use]
    pub fn args(&self) -> Vec<String> {
        crate::pie_instances::split_args(&self.command)
    }

    /// Whether the provider's vectors come from a worker (the `command` provider).
    #[must_use]
    pub fn uses_worker(&self) -> bool {
        self.provider == COMMAND_PROVIDER
    }
}

/// The meaning search preferences of `world`.
#[must_use]
pub fn settings(world: &World) -> MeaningSettings {
    world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map_or_else(
            || MeaningSettings {
                enabled: false,
                provider: LOCAL_PROVIDER.to_owned(),
                command: String::new(),
            },
            |prefs| MeaningSettings {
                enabled: prefs.bool(ENABLED_PREF),
                provider: prefs.text(PROVIDER_PREF),
                command: prefs.text(COMMAND_PREF),
            },
        )
}

/// What a run of meaning search reads: the query's vector, the assets, their facts and the
/// cache, and for the `command` provider the worker that makes the vectors.
#[derive(Debug, Clone)]
pub struct MeaningSource {
    /// The model id.
    pub model: String,
    /// The query's vector; `None` while the worker has not made it yet.
    pub query: Option<Arc<MeaningVector>>,
    /// The assets, in index order.
    pub assets: Arc<[IndexedAsset]>,
    /// The assets' facts in the same order, once the content index has read them.
    pub facts: Option<Arc<[AssetFacts]>>,
    /// The vector cache.
    pub cache: MeaningCache,
    /// The worker making the `command` provider's vectors (`None`: vectors are made in place).
    pub job: Option<MeaningJob>,
}

/// One asset compared with the query.
#[derive(Debug, Clone, PartialEq)]
pub struct Compared {
    /// The asset's project-relative path.
    pub path: String,
    /// The cosine similarity, 0 to 1.
    pub similarity: f32,
    /// Whether its vector was computed now (else cached).
    pub computed: bool,
}

/// What [`MeaningSource::compare`] found at a cursor.
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup {
    /// The asset was compared.
    Compared(Compared),
    /// The worker has not made the query's or the asset's vector yet.
    Pending,
    /// The provider failed (the reason).
    Failed(String),
    /// Past the last asset.
    End,
}

impl MeaningSource {
    /// A source for the built-in provider: the query's vector is made now.
    #[must_use]
    pub fn local(
        query: &str,
        assets: Arc<[IndexedAsset]>,
        facts: Option<Arc<[AssetFacts]>>,
        cache: MeaningCache,
    ) -> Self {
        Self {
            model: LOCAL_MODEL.to_owned(),
            query: Some(Arc::new(embed_query(query))),
            assets,
            facts,
            cache,
            job: None,
        }
    }

    /// Compares the asset at `cursor` with the query. The built-in provider makes a vector it
    /// has not cached; with a worker, a vector not made yet is [`Lookup::Pending`].
    #[must_use]
    pub fn compare(&self, cursor: usize) -> Lookup {
        let Some((path, _)) = self.assets.get(cursor) else {
            return Lookup::End;
        };
        let facts = self.facts.as_ref().and_then(|f| f.get(cursor));
        let key = cache_key(path, facts);
        let Some(job) = &self.job else {
            let Some(query) = &self.query else {
                return Lookup::End;
            };
            let (vector, computed) = self
                .cache
                .vector(&self.model, &key, |_| embed_terms(&asset_terms_with(path, facts)));
            return Lookup::Compared(Compared {
                path: path.clone(),
                similarity: vector.dot(query),
                computed,
            });
        };
        let Some(query) = self.query.clone().or_else(|| job.query()) else {
            return job.waiting();
        };
        match self.cache.get(&self.model, &key) {
            Some(vector) => Lookup::Compared(Compared {
                path: path.clone(),
                similarity: vector.dot(&query),
                computed: false,
            }),
            None => job.waiting(),
        }
    }
}

/// A ranked meaning search over every asset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ranking {
    /// The best hits, best first: `(cursor, path, similarity)`.
    pub hits: Vec<(usize, String, f32)>,
    /// Assets at or above [`MIN_SIMILARITY`].
    pub matches: usize,
    /// Assets compared.
    pub compared: usize,
    /// Vectors computed (the rest came from the cache).
    pub computed: usize,
    /// Assets skipped because the worker has not made their vectors yet.
    pub pending: usize,
    /// Why the provider failed, if it did.
    pub failed: Option<String>,
}

/// Compares every asset of `source` and keeps the best `keep`: higher similarity first, then the
/// path. Assets whose vectors are not made yet are skipped and counted.
#[must_use]
pub fn rank(source: &MeaningSource, keep: usize) -> Ranking {
    let mut ranking = Ranking::default();
    let mut cursor = 0;
    loop {
        match source.compare(cursor) {
            Lookup::End => break,
            Lookup::Failed(reason) => {
                ranking.failed = Some(reason);
                break;
            }
            Lookup::Pending => ranking.pending += 1,
            Lookup::Compared(compared) => {
                ranking.compared += 1;
                ranking.computed += usize::from(compared.computed);
                if compared.similarity >= MIN_SIMILARITY {
                    ranking.matches += 1;
                    ranking.hits.push((cursor, compared.path, compared.similarity));
                }
            }
        }
        cursor += 1;
    }
    ranking
        .hits
        .sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    ranking.hits.truncate(keep);
    ranking
}

// ---------------------------------------------------------------------------------------------
// The `command` provider's worker.

/// One request to a provider: the texts of one kind, at most [`BATCH`] of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedRequest {
    /// `query` (one text: the description) or `assets` (asset texts, [`asset_text`]).
    pub kind: &'static str,
    /// The texts.
    pub texts: Vec<String>,
}

/// What answers a request: one dense vector per text, or why it could not.
pub type EmbedRunner = Arc<dyn Fn(&EmbedRequest) -> Result<Vec<Vec<f32>>, String> + Send + Sync>;

#[derive(Debug, Default)]
struct JobState {
    query: Option<Arc<MeaningVector>>,
    error: Option<String>,
    finished: bool,
}

#[derive(Debug, Default)]
struct JobStatus {
    total: usize,
    done: AtomicUsize,
    cancel: AtomicBool,
    state: Mutex<JobState>,
    changed: Condvar,
}

impl JobStatus {
    fn finish(&self, error: Option<String>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.error = error;
        state.finished = true;
        self.changed.notify_all();
    }
}

/// A worker making the `command` provider's vectors for one query and one asset list; clones
/// share it. It makes the query's vector first, then the assets' in index order, and puts each
/// in the [`MeaningCache`].
#[derive(Clone)]
pub struct MeaningJob {
    status: Arc<JobStatus>,
    model: String,
    query: String,
    assets: Arc<[IndexedAsset]>,
    facts: Option<Arc<[AssetFacts]>>,
}

impl std::fmt::Debug for MeaningJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (done, total) = self.progress();
        f.debug_struct("MeaningJob")
            .field("model", &self.model)
            .field("query", &self.query)
            .field("done", &done)
            .field("total", &total)
            .finish_non_exhaustive()
    }
}

impl MeaningJob {
    /// `(assets done, assets)`: done counts the assets whose vectors are cached.
    #[must_use]
    pub fn progress(&self) -> (usize, usize) {
        (self.status.done.load(Ordering::Acquire), self.status.total)
    }

    /// Whether the worker stopped (finished, failed or cancelled).
    #[must_use]
    pub fn finished(&self) -> bool {
        self.status
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished
    }

    /// Why the worker failed, if it did.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.status
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .error
            .clone()
    }

    /// The query's vector, once made.
    #[must_use]
    pub fn query(&self) -> Option<Arc<MeaningVector>> {
        self.status
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .query
            .clone()
    }

    /// Blocks until the worker stops or `timeout` passes; returns whether it stopped.
    pub fn wait(&self, timeout: Duration) -> bool {
        let state = self.status.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (state, _) = self
            .status
            .changed
            .wait_timeout_while(state, timeout, |s| !s.finished)
            .unwrap_or_else(PoisonError::into_inner);
        state.finished
    }

    /// Asks the worker to stop after its current request.
    pub fn cancel(&self) {
        self.status.cancel.store(true, Ordering::Release);
    }

    /// What a vector the worker has not made yet means now: the failure, a stop without the
    /// vector (cancelled, or the cache was emptied), or pending.
    fn waiting(&self) -> Lookup {
        let state = self.status.state.lock().unwrap_or_else(PoisonError::into_inner);
        match (&state.error, state.finished) {
            (Some(error), _) => Lookup::Failed(error.clone()),
            (None, true) => {
                Lookup::Failed("the meaning provider stopped before it made every vector".to_owned())
            }
            (None, false) => Lookup::Pending,
        }
    }

    fn same(
        &self,
        model: &str,
        query: &str,
        assets: &Arc<[IndexedAsset]>,
        facts: Option<&Arc<[AssetFacts]>>,
    ) -> bool {
        self.model == model
            && self.query == query
            && Arc::ptr_eq(&self.assets, assets)
            && match (&self.facts, facts) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Default)]
struct JobsState {
    current: Option<MeaningJob>,
    started: usize,
}

/// The `command` provider's current worker (a world resource; clones share it). A request for a
/// different query, model, asset list or facts cancels the old worker and starts a new one; an
/// equal request reuses it, so universal search and the agent method share one.
#[derive(Resource, Clone, Default)]
pub struct MeaningJobs {
    state: Arc<Mutex<JobsState>>,
    /// Answers requests instead of the configured program (an embedding host, tests).
    pub runner: Option<EmbedRunner>,
}

impl std::fmt::Debug for MeaningJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeaningJobs")
            .field("started", &self.started())
            .field("runner", &self.runner.is_some())
            .finish_non_exhaustive()
    }
}

impl MeaningJobs {
    /// A worker holder that sends requests to `runner` instead of the configured program.
    #[must_use]
    pub fn with_runner(runner: EmbedRunner) -> Self {
        Self {
            state: Arc::default(),
            runner: Some(runner),
        }
    }

    /// Workers started so far.
    #[must_use]
    pub fn started(&self) -> usize {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).started
    }

    /// The worker for `query` over `assets` and `facts` under `settings`: the current one when it
    /// is for the same, else a new one (the old one is cancelled). Never blocks.
    #[must_use]
    pub fn job(
        &self,
        settings: &MeaningSettings,
        query: &str,
        assets: &Arc<[IndexedAsset]>,
        facts: Option<&Arc<[AssetFacts]>>,
        cache: &MeaningCache,
    ) -> MeaningJob {
        let model = settings.model().unwrap_or_default();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // A failed worker is not reused: asking again retries the program.
        if let Some(job) = &state.current
            && job.same(&model, query, assets, facts)
            && job.error().is_none()
        {
            return job.clone();
        }
        if let Some(old) = state.current.take() {
            old.cancel();
        }
        let job = MeaningJob {
            status: Arc::new(JobStatus {
                total: assets.len(),
                ..JobStatus::default()
            }),
            model,
            query: query.to_owned(),
            assets: Arc::clone(assets),
            facts: facts.cloned(),
        };
        let runner = self
            .runner
            .clone()
            .unwrap_or_else(|| command_runner(settings.args()));
        let worker = job.clone();
        let cache = cache.clone();
        let spawned = std::thread::Builder::new()
            .name("meaning-provider".to_owned())
            .spawn(move || {
                let result = run_job(&worker, &runner, &cache);
                worker.status.finish(result.err());
            });
        if let Err(err) = spawned {
            job.status.finish(Some(format!(
                "could not start the meaning provider's worker: {err}"
            )));
        }
        state.started += 1;
        state.current = Some(job.clone());
        job
    }
}

/// The worker's loop: the query's vector, then the assets' in batches of [`BATCH`]; cached
/// vectors are skipped. Stops between requests when cancelled.
fn run_job(job: &MeaningJob, runner: &EmbedRunner, cache: &MeaningCache) -> Result<(), String> {
    let _span = tracing::debug_span!(target: "regia_editor", "meaning_provider_job").entered();
    let model = job.model.as_str();
    let key = query_key(&job.query);
    let query = match cache.get(model, &key) {
        Some(vector) => vector,
        None => {
            let mut vectors = embed_batch(runner, "query", vec![job.query.clone()])?;
            let vector = Arc::new(vectors.pop().unwrap_or_default());
            cache.insert(model, &key, Arc::clone(&vector));
            vector
        }
    };
    job.status
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .query = Some(query);
    let mut batch: Vec<String> = Vec::with_capacity(BATCH);
    let mut texts: Vec<String> = Vec::with_capacity(BATCH);
    let flush = |batch: &mut Vec<String>, texts: &mut Vec<String>| -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let vectors = embed_batch(runner, "assets", std::mem::take(texts))?;
        for (key, vector) in batch.drain(..).zip(vectors) {
            cache.insert(model, &key, Arc::new(vector));
            job.status.done.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    };
    for (i, (path, _)) in job.assets.iter().enumerate() {
        if job.status.cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let facts = job.facts.as_ref().and_then(|f| f.get(i));
        let key = cache_key(path, facts);
        if cache.get(model, &key).is_some() {
            job.status.done.fetch_add(1, Ordering::AcqRel);
            continue;
        }
        batch.push(key);
        texts.push(asset_text(path, facts));
        if batch.len() == BATCH {
            flush(&mut batch, &mut texts)?;
        }
    }
    flush(&mut batch, &mut texts)
}

/// Asks `runner` for the vectors of `texts` and checks the answer: one vector per text, one
/// length for all of them from 1 to [`MAX_DIMENSIONS`], every value finite.
fn embed_batch(
    runner: &EmbedRunner,
    kind: &'static str,
    texts: Vec<String>,
) -> Result<Vec<MeaningVector>, String> {
    let count = texts.len();
    let vectors = runner(&EmbedRequest { kind, texts })?;
    if vectors.len() != count {
        return Err(format!(
            "the meaning provider answered {} vectors for {count} texts",
            vectors.len()
        ));
    }
    let dimensions = vectors.first().map_or(0, Vec::len);
    if !(1..=MAX_DIMENSIONS).contains(&dimensions) {
        return Err(format!(
            "the meaning provider's vectors must have 1 to {MAX_DIMENSIONS} values (it answered {dimensions})"
        ));
    }
    if vectors.iter().any(|v| v.len() != dimensions) {
        return Err("the meaning provider's vectors differ in length".to_owned());
    }
    if vectors.iter().flatten().any(|v| !v.is_finite()) {
        return Err("the meaning provider answered a value that is not a finite number".to_owned());
    }
    Ok(vectors.iter().map(|v| MeaningVector::from_dense(v)).collect())
}

/// The runner that starts `args` (the program, then its arguments) once per request.
#[must_use]
pub fn command_runner(args: Vec<String>) -> EmbedRunner {
    Arc::new(move |request: &EmbedRequest| run_command(&args, request, COMMAND_TIMEOUT))
}

/// How often [`run_command`] looks whether a program that answered has exited.
const EXIT_POLL: Duration = Duration::from_millis(5);

/// Runs one request: the JSON request on the program's standard input, its standard output read
/// (at most [`MAX_ANSWER_BYTES`]) on a reader thread, and the answer parsed. A program that has
/// not answered and exited after `timeout` is stopped.
fn run_command(args: &[String], request: &EmbedRequest, timeout: Duration) -> Result<Vec<Vec<f32>>, String> {
    use std::process::Stdio;
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| "search.meaning.command names no program".to_owned())?;
    let body = serde_json::to_vec(&json!({
        "protocol": PROTOCOL,
        "kind": request.kind,
        "texts": request.texts,
    }))
    .map_err(|err| format!("could not write the request: {err}"))?;
    let deadline = Instant::now() + timeout;
    let mut child = regia_core::program::command_at(program)
        .args(rest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("could not start `{program}`: {err}"))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("`{program}` has no standard input or output"));
    };
    // The request is written on its own thread: a program that answers before it reads all of
    // its input must not block the writer and the reader on each other's pipes.
    // Nothing waits for it: it ends when the program reads the request or exits.
    std::thread::spawn(move || stdin.write_all(&body));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answer = Vec::new();
        let read = stdout.take(MAX_ANSWER_BYTES + 1).read_to_end(&mut answer);
        let _ = tx.send(read.map(|_| answer));
    });
    let answer = match rx.recv_timeout(timeout) {
        Ok(Ok(answer)) if answer.len() as u64 <= MAX_ANSWER_BYTES => answer,
        Ok(Ok(_)) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "`{program}` answered more than {} MiB",
                MAX_ANSWER_BYTES >> 20
            ));
        }
        Ok(Err(err)) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("could not read the answer of `{program}`: {err}"));
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "`{program}` did not answer within {} s",
                timeout.as_secs()
            ));
        }
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(EXIT_POLL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "`{program}` answered but did not exit within {} s",
                    timeout.as_secs()
                ));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("could not wait for `{program}`: {err}"));
            }
        }
    };
    if !status.success() {
        return Err(format!("`{program}` failed ({status})"));
    }
    parse_answer(&answer).map_err(|why| format!("`{program}` answered {why}"))
}

/// The `vectors` of an answer.
fn parse_answer(answer: &[u8]) -> Result<Vec<Vec<f32>>, String> {
    let value: Value =
        serde_json::from_slice(answer).map_err(|err| format!("text that is not JSON ({err})"))?;
    let vectors = value
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or_else(|| "JSON with no `vectors` array".to_owned())?;
    vectors
        .iter()
        .map(|vector| {
            vector
                .as_array()
                .ok_or_else(|| "a vector that is not an array".to_owned())?
                .iter()
                .map(|v| {
                    v.as_f64()
                        .map(|v| v as f32)
                        .ok_or_else(|| "a vector value that is not a number".to_owned())
                })
                .collect()
        })
        .collect()
}

/// The meaning source of `query` over `assets` and `facts` under `settings` (`None` when the
/// provider cannot run): the built-in provider's, or the `command` provider's with its worker
/// from the world's [`MeaningJobs`] (started now when none is running for the same search).
#[must_use]
pub fn source_for(
    world: &World,
    settings: &MeaningSettings,
    query: &str,
    assets: Arc<[IndexedAsset]>,
    facts: Option<Arc<[AssetFacts]>>,
) -> Option<MeaningSource> {
    let model = settings.model()?;
    let cache = world.get_resource::<MeaningCache>().cloned().unwrap_or_default();
    if !settings.uses_worker() {
        return Some(MeaningSource::local(query, assets, facts, cache));
    }
    let jobs = world.get_resource::<MeaningJobs>().cloned().unwrap_or_default();
    let job = jobs.job(settings, query, &assets, facts.as_ref(), &cache);
    Some(MeaningSource {
        model,
        query: None,
        assets,
        facts,
        cache,
        job: Some(job),
    })
}

/// The facts the meaning provider reads from `world`'s content index: starts the index's facts
/// worker when they are not read yet (never reads in place), and with `wait` blocks until it is
/// done. Returns them once complete, and whether they are still being read.
pub fn index_facts(world: &mut World, wait: bool) -> (Option<Arc<[AssetFacts]>>, bool) {
    let Some(mut index) = world.get_resource_mut::<ContentIndex>() else {
        return (None, false);
    };
    let deferred = index.defer_reads;
    index.defer_reads = true;
    let _ = index.facts_for(false);
    if wait && index.facts_pending() {
        index.finish_facts();
        let _ = index.facts_for(false);
    }
    index.defer_reads = deferred;
    (index.ready_facts(), index.facts_pending())
}

// ---------------------------------------------------------------------------------------------
// The agent method.

fn off_error() -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        "meaning_search_off",
        "meaning search is off",
        "editor.prefs_set { values: { \"search.meaning.enabled\": true } } turns on the local provider (it sends nothing)",
    )
}

/// `editor.meaning_search { query, limit?, explain?, wait? }`.
fn editor_meaning_search(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad = |code: &str, message: &str, hint: &str| RpcError::new(INVALID_PARAMS, code, message, hint);
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .filter(|q| q.len() <= MAX_QUERY_BYTES)
        .ok_or_else(|| {
            bad(
                "bad_query",
                "`query` must be a string of at most 1024 bytes",
                "describe the asset: \"a huge rock\", \"something to light a room\"",
            )
        })?
        .to_owned();
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 20,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| {
                bad(
                    "bad_limit",
                    "`limit` must be a whole number from 1 to 200",
                    "20 is the default",
                )
            })?,
    };
    let explain_hits = match params.get("explain") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            bad(
                "bad_explain",
                "`explain` must be true or false",
                "false is the default",
            )
        })?,
    };
    let wait = match params.get("wait") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("bad_wait", "`wait` must be true or false", "false is the default"))?,
    };
    let settings = settings(world);
    if !settings.enabled {
        return Err(off_error());
    }
    let model = settings.model().ok_or_else(|| {
        let (message, hint) = if settings.provider == COMMAND_PROVIDER {
            (
                "the command provider has no program to run".to_owned(),
                "the owner names the program in search.meaning.command in Preferences",
            )
        } else {
            (
                format!(
                    "this editor cannot run the meaning search provider `{}`",
                    settings.provider
                ),
                "the owner sets search.meaning.provider in Preferences",
            )
        };
        RpcError::new(UNSUPPORTED, "meaning_provider_unavailable", message, hint)
    })?;
    let terms = query_terms(&query);
    if terms.is_empty() {
        return Err(bad(
            "bad_query",
            "the query has no words to search for",
            "describe the asset: \"a huge rock\", \"something to light a room\"",
        ));
    }
    if world.get_resource::<ContentIndex>().is_none()
        && let Some(root) = crate::mesh_source::project_root(world)
    {
        let mut index = ContentIndex::default();
        index.ensure(Some(root.as_path()));
        world.insert_resource(index);
    }
    world.get_resource_or_insert_with(MeaningCache::default);
    world.get_resource_or_insert_with(MeaningJobs::default);
    let (facts, facts_reading) = index_facts(world, wait);
    let assets = world.get_resource::<ContentIndex>().map(ContentIndex::assets);
    let note = assets.is_none().then_some("no asset index (open a project)");
    let source = source_for(
        world,
        &settings,
        &query,
        assets.unwrap_or_else(|| Arc::from(Vec::new())),
        facts,
    )
    .ok_or_else(off_error)?;
    if wait && let Some(job) = &source.job {
        job.wait(WAIT_CAP);
    }
    let ranking = {
        let _span = tracing::debug_span!(target: "regia_editor", "meaning_search_rank").entered();
        rank(&source, limit)
    };
    if let Some(reason) = ranking.failed {
        return Err(RpcError::new(
            INTERNAL_ERROR,
            "meaning_provider_failed",
            reason,
            "check the program in search.meaning.command (book page Meaning search, The command provider)",
        ));
    }
    let (done, total) = source
        .job
        .as_ref()
        .map_or((source.assets.len(), source.assets.len()), MeaningJob::progress);
    let computing = source.job.as_ref().is_some_and(|job| !job.finished()) || ranking.pending > 0;
    let facts_state = if source.facts.is_some() {
        "ready"
    } else if facts_reading {
        "reading"
    } else {
        "none"
    };
    let hits: Vec<Value> = ranking
        .hits
        .iter()
        .enumerate()
        .map(|(index, (cursor, path, similarity))| {
            let mut hit = json!({
                "index": index,
                "path": path,
                "name": path.rsplit('/').next().unwrap_or(path),
                "type": crate::asset_search::asset_type(path),
                "score": score(*similarity),
                "similarity": similarity,
            });
            if explain_hits {
                let facts = source.facts.as_ref().and_then(|f| f.get(*cursor));
                let why = explain_with(&query, path, facts);
                hit["shared"] = json!({ "terms": why.terms, "concepts": why.concepts });
            }
            hit
        })
        .collect();
    Ok(json!({
        "query": query,
        "terms": terms,
        "provider": settings.provider,
        "model": model,
        "assets": ranking.compared,
        "matches": ranking.matches,
        "computed": ranking.computed,
        "cached": source.cache.len(),
        "min_similarity": MIN_SIMILARITY,
        "status": if computing { "computing" } else { "done" },
        "progress": { "done": done, "total": total },
        "facts": facts_state,
        "note": note,
        "hits": hits,
    }))
}

/// The meaning search agent method, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.meaning_search",
            tool: "meaning_search",
            description: "Meaning search: describe an asset in words (\"a huge rock\", \"something to light a room\") and \
                get the project's assets ranked by meaning, not only by shared letters. Off until the preference \
                search.meaning.enabled is on (error meaning_search_off); the local provider runs in the editor and \
                sends nothing, the command provider runs the owner's program on a worker (status computing until \
                it made every vector; wait blocks until then). An asset's authored tags join its description once \
                the content index has read them (facts). explain lists the words and concepts each hit shares with \
                the query. Universal search (editor.search) has the same results as its meaning provider (prefix d:).",
            params: &[
                ParamSchema {
                    name: "query",
                    kind: "string",
                    required: true,
                    description: "The description, at most 1024 bytes (\"a huge rock\").",
                },
                ParamSchema {
                    name: "limit",
                    kind: "integer",
                    required: false,
                    description: "Hits returned, 1 to 200 (default 20); matches counts every hit.",
                },
                ParamSchema {
                    name: "explain",
                    kind: "boolean",
                    required: false,
                    description: "true: each hit lists the words and concepts it shares with the query.",
                },
                ParamSchema {
                    name: "wait",
                    kind: "boolean",
                    required: false,
                    description: "true: wait for the content index's facts and the command provider's vectors (at most 30 s).",
                },
            ],
            result: "{ query, terms, provider, model, assets, matches, computed, cached, min_similarity, status, progress: { done, total }, facts, note, hits: [{ index, path, name, type, score, similarity, shared?: { terms, concepts } }] }",
            mutating: false,
            permission: Permission::Read,
        },
        editor_meaning_search as Handler,
    )]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::editor_prefs::{EditorPreferences, PrefValue};

    const ASSETS: &[&str] = &[
        "props/boulder_large.glb",
        "props/stone_wall.glb",
        "props/rocket_launcher.glb",
        "props/oil_lantern.glb",
        "props/wooden_crate.glb",
        "textures/grass_albedo.png",
        "audio/ui/button_click.ogg",
        "music/forest_theme.ogg",
        "levels/harbor.level.ron",
        "props/smallPebble02.glb",
    ];

    fn source(query: &str) -> MeaningSource {
        let index = ContentIndex::from_listing(None, ASSETS.iter().map(|s| (*s).to_owned()));
        MeaningSource::local(query, index.assets(), None, MeaningCache::default())
    }

    fn paths(ranking: &Ranking) -> Vec<&str> {
        ranking.hits.iter().map(|(_, p, _)| p.as_str()).collect()
    }

    fn code(err: RpcError) -> String {
        err.data.unwrap()["code"].as_str().unwrap().to_owned()
    }

    fn world_with(enabled: bool) -> World {
        let mut world = World::new();
        let mut prefs = EditorPreferences::default();
        prefs.set(ENABLED_PREF, &PrefValue::Bool(enabled)).unwrap();
        world.insert_resource(prefs);
        world.insert_resource(ContentIndex::from_listing(
            None,
            ASSETS.iter().map(|s| (*s).to_owned()),
        ));
        world
    }

    #[test]
    fn words_split_on_case_digits_and_separators() {
        assert_eq!(
            split_words("props/smallPebble02.glb"),
            ["props", "small", "pebble", "glb"]
        );
        assert_eq!(split_words("a  b"), Vec::<String>::new());
        assert_eq!(stem("stones"), "stone");
        assert_eq!(stem("boxes"), "box");
        assert_eq!(stem("berries"), "berry");
        assert_eq!(stem("glass"), "glass");
        assert_eq!(stem("bus"), "bus");
        assert_eq!(query_terms("Show me some huge rocks"), ["huge", "rock"]);
    }

    #[test]
    fn vectors_are_unit_length_and_cosine_is_symmetric() {
        let a = embed_asset("props/boulder_large.glb");
        let b = embed_query("a huge rock");
        assert!((a.dot(&a) - 1.0).abs() < 1e-5);
        assert!((a.dot(&b) - b.dot(&a)).abs() < 1e-6);
        assert!(MeaningVector::from_features(vec![(3, 0.0)]).is_empty());
        assert_eq!(embed_query("the of a").dot(&a), 0.0);
        let dense = MeaningVector::from_dense(&[3.0, 4.0]);
        assert!((dense.dot(&MeaningVector::from_dense(&[3.0, 4.0])) - 1.0).abs() < 1e-6);
        assert_eq!(dense.len(), 2);
    }

    /// The named test of AI-03: a description that shares no word with the asset finds it, and
    /// meaning outranks spelling.
    #[test]
    fn meaning_search_ranks_by_meaning_not_spelling() {
        let ranking = rank(&source("a huge rock"), 10);
        let found = paths(&ranking);
        assert_eq!(found.first(), Some(&"props/boulder_large.glb"), "{found:?}");
        let pebble = found.iter().position(|p| *p == "props/smallPebble02.glb");
        let rocket = found.iter().position(|p| *p == "props/rocket_launcher.glb");
        assert!(pebble.is_some(), "{found:?}");
        assert!(rocket.is_none() || rocket > pebble, "{found:?}");
        assert!(!found.contains(&"audio/ui/button_click.ogg"), "{found:?}");
        let light_ranking = rank(&source("something to light a room"), 10);
        let light = paths(&light_ranking).first().copied();
        assert_eq!(light, Some("props/oil_lantern.glb"));
        let tune_ranking = rank(&source("a calm song"), 10);
        let tune = paths(&tune_ranking).first().copied();
        assert_eq!(tune, Some("music/forest_theme.ogg"));
        let why = explain("a huge rock", "props/boulder_large.glb");
        assert!(why.terms.is_empty());
        assert_eq!(why.concepts, ["large", "rock"]);
    }

    #[test]
    fn ranking_is_deterministic_and_the_cache_fills_once() {
        let src = source("wooden box");
        let first = rank(&src, 5);
        assert_eq!(first.compared, ASSETS.len());
        assert_eq!(first.computed, ASSETS.len());
        assert_eq!(src.cache.len(), ASSETS.len());
        let second = rank(&src, 5);
        assert_eq!(second.computed, 0);
        assert_eq!(first.hits, second.hits);
        assert_eq!(paths(&first).first(), Some(&"props/wooden_crate.glb"));
        // A new model empties the cache.
        let (_, made) = src
            .cache
            .vector("other-model", "props/wooden_crate.glb", embed_asset);
        assert!(made);
        assert_eq!(src.cache.len(), 1);
    }

    #[test]
    fn agent_method_is_off_by_default_and_ranks_when_on() {
        let mut world = World::new();
        let err = editor_meaning_search(&mut world, &json!({ "query": "rock" })).unwrap_err();
        assert_eq!(code(err), "meaning_search_off");
        let mut world = world_with(false);
        let err = editor_meaning_search(&mut world, &json!({ "query": "rock" })).unwrap_err();
        assert_eq!(code(err), "meaning_search_off");
        let mut world = world_with(true);
        let out = editor_meaning_search(
            &mut world,
            &json!({ "query": "a huge rock", "limit": 3, "explain": true }),
        )
        .unwrap();
        assert_eq!(out["provider"], "local");
        assert_eq!(out["model"], LOCAL_MODEL);
        assert_eq!(out["assets"], ASSETS.len());
        assert_eq!(out["hits"][0]["path"], "props/boulder_large.glb");
        assert_eq!(out["hits"][0]["type"], "mesh");
        assert_eq!(out["hits"][0]["shared"]["concepts"], json!(["large", "rock"]));
        assert!(out["hits"].as_array().unwrap().len() <= 3);
        assert_eq!(out["cached"], ASSETS.len());
        for (params, expected) in [
            (json!({}), "bad_query"),
            (json!({ "query": 3 }), "bad_query"),
            (json!({ "query": "the a" }), "bad_query"),
            (json!({ "query": "r".repeat(MAX_QUERY_BYTES + 1) }), "bad_query"),
            (json!({ "query": "rock", "limit": 0 }), "bad_limit"),
            (json!({ "query": "rock", "limit": 201 }), "bad_limit"),
            (json!({ "query": "rock", "explain": "yes" }), "bad_explain"),
        ] {
            assert_eq!(
                code(editor_meaning_search(&mut world, &params).unwrap_err()),
                expected,
                "{params}"
            );
        }
    }

    #[test]
    fn registered_meaning_search_returns_explanations_without_document_edits() {
        use regia_agent::extension::AgentExtension;
        use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};

        fn rpc(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
            match call_local(world, method, params.clone(), None) {
                LocalReply::Done(result) => result,
                LocalReply::Pending(_) => panic!("meaning search is synchronous"),
            }
        }

        let mut world = world_with(false);
        world.insert_resource(crate::command::UndoStack::default());
        world.insert_resource(regia_app::prelude::Time::default());
        crate::agent_ext::install(&mut world);
        world.insert_resource(AgentPermissions {
            config: AgentConfig {
                permissions: ["read".to_owned(), "edit_scene".to_owned()].into_iter().collect(),
                ..Default::default()
            },
            source: None,
        });
        let extension = world.resource::<AgentExtension>().clone();
        let (schema, _) = extension.method("editor.meaning_search").unwrap();
        assert!(!schema.mutating);
        assert_eq!(schema.permission, Permission::Read);
        let params = json!({ "query": "a huge rock", "limit": 5, "explain": true });
        assert_eq!(
            code(rpc(&mut world, "editor.meaning_search", &params).unwrap_err()),
            "meaning_search_off"
        );
        rpc(
            &mut world,
            "editor.prefs_set",
            &json!({ "values": { "search.meaning.enabled": true } }),
        )
        .unwrap();
        assert_eq!(
            code(
                rpc(
                    &mut world,
                    "editor.prefs_set",
                    &json!({ "values": { "search.meaning.provider": "local" } })
                )
                .unwrap_err()
            ),
            "pref_owner_only"
        );
        assert_eq!(
            code(
                rpc(
                    &mut world,
                    "editor.prefs_set",
                    &json!({ "values": { "search.meaning.command": "embedder" } })
                )
                .unwrap_err()
            ),
            "pref_owner_only"
        );
        world.insert_resource(AgentPermissions {
            config: AgentConfig {
                read_only: true,
                permissions: ["read".to_owned()].into_iter().collect(),
                ..Default::default()
            },
            source: None,
        });
        let out = rpc(&mut world, "editor.meaning_search", &params).unwrap();
        assert_eq!(out["hits"][0]["path"], "props/boulder_large.glb");
        assert_eq!(out["hits"][0]["shared"]["concepts"], json!(["large", "rock"]));
        let again = rpc(&mut world, "editor.meaning_search", &params).unwrap();
        assert_eq!(again["hits"], out["hits"]);
        assert_eq!(again["computed"], 0);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        world
            .resource_mut::<AgentPermissions>()
            .config
            .permissions
            .remove("read");
        assert_eq!(
            rpc(&mut world, "editor.meaning_search", &params)
                .unwrap_err()
                .code,
            regia_agent::protocol::PERMISSION_DENIED
        );
        world
            .resource_mut::<AgentPermissions>()
            .config
            .permissions
            .insert("read".to_owned());
        world
            .resource_mut::<EditorPreferences>()
            .set(ENABLED_PREF, &PrefValue::Bool(false))
            .unwrap();
        assert_eq!(
            code(rpc(&mut world, "editor.meaning_search", &params).unwrap_err()),
            "meaning_search_off"
        );
    }

    /// A stand-in embedding program: three dimensions (stone, light, anything else) picked by
    /// words of the text, so the ranking is known.
    fn fake_vector(text: &str) -> Vec<f32> {
        let words = split_words(text);
        let has = |targets: &[&str]| targets.iter().any(|w| words.iter().any(|t| t == w));
        if has(&["rock", "boulder", "pebble", "stone"]) {
            vec![1.0, 0.0, 0.0]
        } else if has(&["lantern", "light"]) {
            vec![0.0, 1.0, 0.0]
        } else {
            vec![0.0, 0.0, 1.0]
        }
    }

    type Requests = Arc<Mutex<Vec<EmbedRequest>>>;

    fn recording_runner() -> (EmbedRunner, Requests) {
        let requests: Requests = Arc::default();
        let seen = Arc::clone(&requests);
        let runner: EmbedRunner = Arc::new(move |request: &EmbedRequest| {
            seen.lock().unwrap().push(request.clone());
            Ok(request.texts.iter().map(|t| fake_vector(t)).collect())
        });
        (runner, requests)
    }

    fn command_world(runner: Option<EmbedRunner>) -> World {
        let mut world = world_with(true);
        {
            let mut prefs = world.resource_mut::<EditorPreferences>();
            prefs
                .set(PROVIDER_PREF, &PrefValue::Text(COMMAND_PROVIDER.to_owned()))
                .unwrap();
            prefs
                .set(
                    COMMAND_PREF,
                    &PrefValue::Text("embedder --model \"small one\"".to_owned()),
                )
                .unwrap();
        }
        world.insert_resource(MeaningJobs {
            runner,
            ..MeaningJobs::default()
        });
        world
    }

    /// The `command` provider: vectors come from the configured program on a worker, in
    /// batches, the query first; `wait` returns the finished ranking and a repeat reuses the
    /// worker and the cache.
    #[test]
    fn command_provider_ranks_with_vectors_from_the_configured_program() {
        let (runner, requests) = recording_runner();
        let mut world = command_world(Some(runner));
        let params = json!({ "query": "a heavy rock", "limit": 3, "wait": true });
        let out = editor_meaning_search(&mut world, &params).unwrap();
        assert_eq!(out["provider"], COMMAND_PROVIDER);
        assert_eq!(out["model"], command_model("embedder --model \"small one\""));
        assert!(out["model"].as_str().unwrap().starts_with("command-"));
        assert_eq!(out["status"], "done");
        assert_eq!(
            out["progress"],
            json!({ "done": ASSETS.len(), "total": ASSETS.len() })
        );
        let hits: Vec<&str> = out["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            hits,
            [
                "props/boulder_large.glb",
                "props/smallPebble02.glb",
                "props/stone_wall.glb"
            ]
        );
        {
            let seen = requests.lock().unwrap();
            assert_eq!(seen.len(), 2, "{seen:?}");
            assert_eq!(seen[0].kind, "query");
            assert_eq!(seen[0].texts, ["a heavy rock"]);
            assert_eq!(seen[1].kind, "assets");
            assert_eq!(seen[1].texts.len(), ASSETS.len());
            assert_eq!(seen[1].texts[0], "audio/ui/button_click.ogg (audio)");
            assert!(
                seen[1]
                    .texts
                    .contains(&"props/boulder_large.glb (mesh)".to_owned())
            );
        }
        let again = editor_meaning_search(&mut world, &params).unwrap();
        assert_eq!(again["hits"], out["hits"]);
        assert_eq!(world.resource::<MeaningJobs>().started(), 1);
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "the repeat asks the program nothing"
        );
        // A new query reuses the cached asset vectors: one request, for the query.
        let other = editor_meaning_search(
            &mut world,
            &json!({ "query": "something to light a room", "wait": true }),
        )
        .unwrap();
        assert_eq!(other["hits"][0]["path"], "props/oil_lantern.glb");
        assert_eq!(world.resource::<MeaningJobs>().started(), 2);
        assert_eq!(requests.lock().unwrap().len(), 3);
        assert_eq!(requests.lock().unwrap()[2].kind, "query");
    }

    /// Without `wait` the method answers at once while the worker runs, and a provider that
    /// fails or answers badly is `meaning_provider_failed`.
    #[test]
    fn command_provider_reports_progress_and_failures() {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        let runner: EmbedRunner = Arc::new(move |request: &EmbedRequest| {
            if request.kind == "assets" {
                gate.lock()
                    .unwrap()
                    .recv()
                    .map_err(|_| "released without an answer".to_owned())?;
            }
            Ok(request.texts.iter().map(|t| fake_vector(t)).collect())
        });
        let mut world = command_world(Some(runner));
        let out = editor_meaning_search(&mut world, &json!({ "query": "a heavy rock" })).unwrap();
        assert_eq!(out["status"], "computing");
        assert_eq!(out["progress"], json!({ "done": 0, "total": ASSETS.len() }));
        assert_eq!(out["hits"], json!([]));
        release.send(()).unwrap();
        let done =
            editor_meaning_search(&mut world, &json!({ "query": "a heavy rock", "wait": true })).unwrap();
        assert_eq!(done["status"], "done");
        assert_eq!(done["hits"][0]["path"], "props/boulder_large.glb");
        assert_eq!(world.resource::<MeaningJobs>().started(), 1);

        let failing: EmbedRunner = Arc::new(|_: &EmbedRequest| Err("the model is not loaded".to_owned()));
        let mut world = command_world(Some(failing));
        let params = json!({ "query": "a heavy rock", "wait": true });
        let err = editor_meaning_search(&mut world, &params).unwrap_err();
        assert!(err.message.contains("the model is not loaded"), "{}", err.message);
        assert_eq!(code(err), "meaning_provider_failed");
        // Asking again retries the program.
        let _ = editor_meaning_search(&mut world, &params);
        assert_eq!(world.resource::<MeaningJobs>().started(), 2);
        let short: EmbedRunner = Arc::new(|_: &EmbedRequest| Ok(vec![vec![1.0]; 1]));
        let mut world = command_world(Some(short));
        let err = editor_meaning_search(&mut world, &params).unwrap_err();
        assert_eq!(code(err), "meaning_provider_failed");
        let bad_values: EmbedRunner =
            Arc::new(|r: &EmbedRequest| Ok(r.texts.iter().map(|_| vec![f32::NAN]).collect()));
        let mut world = command_world(Some(bad_values));
        assert_eq!(
            code(editor_meaning_search(&mut world, &params).unwrap_err()),
            "meaning_provider_failed"
        );
        let mut world = command_world(None);
        world
            .resource_mut::<EditorPreferences>()
            .set(COMMAND_PREF, &PrefValue::Text("  ".to_owned()))
            .unwrap();
        assert_eq!(
            code(editor_meaning_search(&mut world, &params).unwrap_err()),
            "meaning_provider_unavailable"
        );
        assert_eq!(
            code(editor_meaning_search(&mut world, &json!({ "query": "rock", "wait": 1 })).unwrap_err()),
            "bad_wait"
        );
    }

    /// The program speaks the JSON protocol on its standard input and output.
    #[cfg(unix)]
    #[test]
    fn command_runner_speaks_the_json_protocol() {
        let sh = |script: &str| vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()];
        let request = EmbedRequest {
            kind: "assets",
            texts: vec!["props/a.glb (mesh)".to_owned(), "props/b.glb (mesh)".to_owned()],
        };
        // Echoes a fixed answer only when the request names the protocol and both texts.
        let script = format!(
            "req=$(cat); case \"$req\" in *'\"protocol\":\"{PROTOCOL}\"'*'props/b.glb'*) \
             printf '{{\"vectors\":[[1,0],[0,2.5]]}}' ;; *) exit 3 ;; esac"
        );
        let vectors = command_runner(sh(&script))(&request).unwrap();
        assert_eq!(vectors, [vec![1.0, 0.0], vec![0.0, 2.5]]);
        let err = command_runner(sh("cat >/dev/null; exit 3"))(&request).unwrap_err();
        assert!(err.contains("failed"), "{err}");
        let err = command_runner(sh("cat >/dev/null; echo not json"))(&request).unwrap_err();
        assert!(err.contains("not JSON"), "{err}");
        let err = command_runner(sh("cat >/dev/null; echo '{}'"))(&request).unwrap_err();
        assert!(err.contains("no `vectors`"), "{err}");
        let err = command_runner(vec!["regia-no-such-program-for-meaning".to_owned()])(&request).unwrap_err();
        assert!(err.contains("could not start"), "{err}");
        assert!(command_runner(Vec::new())(&request).is_err());
    }

    /// Authored tags join an asset's description (the built-in provider's terms and the text the
    /// command provider receives), and a tag change changes the cache key.
    #[test]
    fn meaning_text_includes_asset_tags_and_cache_follows_facts() {
        let mut facts = AssetFacts::default();
        facts.tags.insert("ext".to_owned(), "glb".to_owned());
        facts.tags.insert("folder".to_owned(), "props".to_owned());
        assert_eq!(
            cache_key("props/crate_07.glb", Some(&facts)),
            "props/crate_07.glb"
        );
        assert_eq!(
            asset_text("props/crate_07.glb", Some(&facts)),
            "props/crate_07.glb (mesh)"
        );
        facts.tags.insert("look".to_owned(), "mossy boulder".to_owned());
        let mossy = cache_key("props/crate_07.glb", Some(&facts));
        assert_ne!(mossy, "props/crate_07.glb");
        assert_eq!(
            asset_text("props/crate_07.glb", Some(&facts)),
            "props/crate_07.glb (mesh) look=mossy boulder"
        );
        facts.tags.insert("look".to_owned(), "clean".to_owned());
        assert_ne!(cache_key("props/crate_07.glb", Some(&facts)), mossy);

        let root = regia_test_utils::unique_temp_dir("meaning_tags");
        for rel in [
            "assets/props/crate_07.glb",
            "assets/misc/barrel.glb",
            "assets/audio/click.ogg",
            "config/asset_tags.ron",
        ] {
            std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            regia_test_utils::write_atomic(&root.join(rel), b"x").unwrap();
        }
        regia_test_utils::write_atomic(
            &root.join("config/asset_tags.ron"),
            b"(format_version: 1, rules: [(paths: [\"assets/props/**\"], tags: {\"look\": \"mossy boulder\"})])",
        )
        .unwrap();
        let mut world = world_with(true);
        let mut index = ContentIndex::default();
        index.ensure(Some(&root));
        world.insert_resource(index);
        let out = editor_meaning_search(
            &mut world,
            &json!({ "query": "a huge rock", "explain": true, "wait": true }),
        )
        .unwrap();
        assert_eq!(out["facts"], "ready");
        let hits = out["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0]["path"], "assets/props/crate_07.glb");
        assert!(
            hits[0]["shared"]["concepts"]
                .as_array()
                .unwrap()
                .contains(&json!("rock")),
            "{out}"
        );
        assert!(
            !world.resource::<ContentIndex>().defer_reads,
            "the index's own setting returns"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The command worker splits large asset lists into batches of at most [`BATCH`], cancels a
    /// superseded worker between batches, and rejects malformed vector shapes.
    #[test]
    fn command_provider_batches_assets_and_cancels_superseded_jobs() {
        let many: Vec<String> = (0..40).map(|i| format!("props/item_{i:02}.glb")).collect();
        let (runner, requests) = recording_runner();
        let mut world = command_world(Some(runner));
        world.insert_resource(ContentIndex::from_listing(None, many.clone()));
        let out =
            editor_meaning_search(&mut world, &json!({ "query": "a heavy rock", "wait": true })).unwrap();
        assert_eq!(out["status"], "done");
        assert_eq!(out["progress"], json!({ "done": 40, "total": 40 }));
        {
            let seen = requests.lock().unwrap();
            assert_eq!(seen.len(), 3, "{seen:?}");
            assert_eq!(seen[0].kind, "query");
            assert_eq!(seen[1].kind, "assets");
            assert_eq!(seen[1].texts.len(), BATCH);
            assert_eq!(seen[2].kind, "assets");
            assert_eq!(seen[2].texts.len(), 40 - BATCH);
        }

        // Validation of empty, mismatched and overlong vector shapes.
        let empty: EmbedRunner = Arc::new(|r: &EmbedRequest| Ok(vec![Vec::new(); r.texts.len()]));
        assert!(embed_batch(&empty, "query", vec!["rock".to_owned()]).is_err());
        let uneven: EmbedRunner = Arc::new(|_: &EmbedRequest| Ok(vec![vec![1.0], vec![1.0, 2.0]]));
        assert!(embed_batch(&uneven, "assets", vec!["a".to_owned(), "b".to_owned()]).is_err());
        let huge: EmbedRunner =
            Arc::new(|r: &EmbedRequest| Ok(vec![vec![1.0; MAX_DIMENSIONS + 1]; r.texts.len()]));
        assert!(embed_batch(&huge, "query", vec!["rock".to_owned()]).is_err());

        // A newer query cancels an in-flight worker before its second batch runs.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let asset_batches = Arc::new(AtomicUsize::new(0));
        let batches_seen = Arc::clone(&asset_batches);
        let slow: EmbedRunner = Arc::new(move |request: &EmbedRequest| {
            if request.kind == "assets" && batches_seen.fetch_add(1, Ordering::AcqRel) == 0 {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            Ok(request.texts.iter().map(|t| fake_vector(t)).collect())
        });
        let jobs = MeaningJobs {
            runner: Some(slow),
            ..MeaningJobs::default()
        };
        let settings = MeaningSettings {
            enabled: true,
            provider: COMMAND_PROVIDER.to_owned(),
            command: "embedder".to_owned(),
        };
        let index = ContentIndex::from_listing(None, many);
        let assets = index.assets();
        let cache = MeaningCache::default();
        let first = jobs.job(&settings, "first query", &assets, None, &cache);
        entered_rx.recv().unwrap();
        let second = jobs.job(&settings, "second query", &assets, None, &cache);
        release_tx.send(()).unwrap();
        assert!(first.wait(Duration::from_secs(30)));
        assert!(second.wait(Duration::from_secs(30)));
        assert_eq!(jobs.started(), 2);
        // The cancelled first job stops after its first batch (32 of 40) instead of running batch 2.
        assert_eq!(first.progress(), (BATCH, 40));
        assert_eq!(second.progress(), (40, 40));
    }

    /// The time limit also covers a program that closes its output and does not exit.
    #[cfg(unix)]
    #[test]
    fn command_runner_stops_a_program_that_hangs_after_its_answer() {
        let args = ["sh", "-c", "printf '{\"vectors\":[[1]]}'; exec >&-; exec sleep 5"]
            .map(str::to_owned)
            .to_vec();
        let request = EmbedRequest {
            kind: "query",
            texts: vec!["rock".to_owned()],
        };
        let err = run_command(&args, &request, Duration::from_secs(1)).expect_err("stopped");
        assert!(err.contains("did not exit"), "{err}");
    }
}

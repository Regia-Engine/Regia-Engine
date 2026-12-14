# Model prefab (`regia_asset::ModelPrefab`), format version 1

The read-only prefab an imported model generates (P-166, ADR-10191 (5), ADR-12509 (5)). It is the payload of the
model's `prefab/model` sub-asset (`AssetId::sub_asset(source, "prefab/model")`), a cooked file (`FCKD` header, type tag
`regia_asset::ModelPrefab`) in the dev cache (`.regia/cooked/<os>/<id>.fckd`) and in paks. The schema hash is
`model-prefab` in [`format-hashes.ron`](format-hashes.ron).

**Every model import writes one.** The glTF importer and the importers that convert to glTF (FBX, OBJ, PLY, STL, USD)
write it beside the `model` sub-asset, with its own `.meta` entry.

## Fields

| Field | Type | Meaning |
|---|---|---|
| `format_version` | `u32` | 1 |
| `model` | asset id | The `model` sub-asset of the same source: the id the import recorded in the `.meta` (a rename-preserving re-import may keep an older one). It is also the sub-asset's only dependency, so a pak that ships the prefab ships the model |

The payload holds no path and no name. A moved or renamed source keeps its `.meta` ids, so the prefab stays valid; the
source path is resolved from the asset registry when the prefab is instantiated.

## What it instantiates

The prefab instantiates as the model does when it is dropped into a level: one root entity, named for the source file's
stem (`ModelPrefab::root_name_for`, `Model` when the stem is empty), that draws the whole model
(`MeshSource { mesh: <source path> }`). It has no per-node hierarchy, because the cook bakes node transforms into the
mesh parts.

## Read-only

The prefab is an import sub-asset: every re-import rewrites it. The editor opens it read-only and never saves over it
(`prefab_read_only`). To change it, derive a user prefab with **Create prefab from** (`editor.prefab_from_model`), which
writes a `.prefab.ron` whose root draws the same model and is fully editable.

## Rules

`ModelPrefab::validate` refuses a nil `model` id with the agent code `model_prefab_invalid`. The other codes:
`model_prefab_corrupt` (does not decode), `model_prefab_version` (another version, checked before the rest of the
payload is read) and `model_prefab_wrong_type` (a cooked file of another type).

## Migration

Version 1 is the first version: there is nothing to migrate. `regia upgrade-project` knows the format (`model-prefab`,
`.fckd`, cooked files of other types skipped) and reports such files as current. A cache cooked before this format has
no such sub-assets; the next `regia cook` re-imports every model (glTF importer 1.16.0, converted-model importers
FBX/OBJ/PLY/STL 1.4.0 and USD 1.2.0). A later version of this format bumps those importer versions too, so every cache
recooks.

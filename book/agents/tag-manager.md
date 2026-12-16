# Tag manager (agents)

The Tag Manager panel (Window ▸ Tag Manager, panel id `tag_manager`, ADR-13416) shows every gameplay
tag the project's `*.tags.ron` tables declare as one dotted tree. The `editor.tag_*` methods do the
same edits the panel does. Tag tables and the runtime `TagRegistry` are described in
[Gameplay tags](gameplay-tags.md).

## The tree

- Each tag lists its **sources**: the tables that declare it, each with its description. The
  description is the tag's comment and shows as the row's tooltip.
- A parent that no table declares (`Combat` when only `Combat.Damage.Fire` is declared) is
  **implicit**. It is still a valid tag: the registry declares every parent.
- A tag declared by two or more tables is a **duplicate**. The panel marks it with a warning glyph,
  and `editor.tag_tree` lists it under `duplicates`.
- A **redirect** is an old name that maps to a new one. It is stored in the table as a declaration
  whose description is `redirect:<new name>`, so the table format does not change. Redirects are
  not tags. They are listed separately and are not offered by the picker as their own names.
- The scan walks the project for `*.tags.ron` files, at most 50 000 files and 24 levels deep. It
  skips `target`, `.git` and hidden directories. The panel scans on a worker thread and shows the
  last tree until the new one is ready.

## Edits and undo

Each edit is **one step** on the editor's global undo stack. Undo restores the exact previous text
of every file the edit wrote. A rename or delete also restores the tag sets of the level entities
it changed.

- **Rewrites drop `//` comments.** An edit rewrites a whole table with the table serializer, so
  `//` comments in that table are lost. The result lists those tables under `comments_dropped`.
  Tag descriptions are kept. Undo brings the comments back.
- **Add** (`editor.tag_add`) declares the tag in one table, chosen in this order:
  1. the `file` you name;
  2. the table that declares the tag's nearest declared relative;
  3. the project's first table;
  4. `assets/game.tags.ron`, which is created if it does not exist.
- **Rename** (`editor.tag_rename`) renames the tag and every tag below it in every table that
  declares them.
  - With `redirect` (default on), each old name stays in the table as a redirect, so saved data
    that names the old tag loads as the new tag with no error. Renaming a tag back to an old name
    drops the redirect instead of making a cycle. A redirect that pointed into the renamed branch is
    updated to point at the new name.
  - With `fix_references` (default on), quoted references in the project's `.ron` data files are
    rewritten: an exact `"Old.Name"` or `"Old.Name.Child"` string. Other strings, comments and
    escaped quotes are left as they are.
  - Level entities whose `TagContainer` holds a renamed tag get the new name.
  - The new name may not be inside the old name's branch, and may not already be declared.
- **Delete** (`editor.tag_delete`) removes the tag, every tag below it, and the redirects that lead
  to them.
  - It is refused with `tag_in_use` while `.ron` data files or level entities use those tags.
  - `force` deletes anyway and removes the tags from level entities. It does not touch data files.
  - The panel only enables Delete after **Find usages** has run, and shows **Delete anyway** when
    the tag is in use.
- **Comment** (`editor.tag_comment`) sets the description in the declaring table, or in `file` when
  the tag is declared twice. Setting a comment on an implicit parent declares it. A comment may not
  start with `redirect:`.

## Picking tags

In the inspector, a `TagContainer` field shows its tags as chips. Each chip has a remove button,
and the **+** button opens a picker. A `Tag` field opens the same picker.

- The picker lists only declared tags, including implicit parents, and filters by the search text.
- Enter adds the typed name only if it is declared. Otherwise the picker shows why it refused.
- A redirected old name is stored as its new name.

`editor.tag_pick` does the same thing for one entity:

- It adds the `TagContainer` component when the entity has none.
- It refuses an undeclared tag with `undeclared_tag` and changes nothing.
- With `remove`, it takes a held tag off.

## Unknown tags

A level can hold tags that no table declares, for example after a table was edited by hand.

- `editor.tag_unknown` lists each level entity with such tags:
  - `unknown`: tags that no table declares;
  - `redirected`: old names that a redirect renames, each with its new name.
- `editor.tag_cleanup` removes every unknown tag and replaces every redirected name, across all
  entities, as **one** undo step.
- The panel's **Find unknown tags** and **Clean up** buttons do the same.
- Clean-up refuses an unreadable table with `tag_table_invalid`, preserving the held tags and undo history.
- If the project has no tag tables, clean-up is refused with `no_tag_tables`. Otherwise it
  would remove every tag.

## Methods

| Method | Params | Result |
|---|---|---|
| `editor.tag_tree` | `prefix?`, `search?` | `count`, `tags` (`name`, `implicit`, `duplicate`, `comment`, `sources`), `tables` (`file`, `ok`), `redirects` (`from`, `to`, `file`), `duplicates`, `problems` |
| `editor.tag_add` | `name`, `file?`, `comment?` | `name`, `result` |
| `editor.tag_rename` | `name`, `new_name`, `redirect?` (true), `fix_references?` (true) | `name`, `new_name`, `result` |
| `editor.tag_delete` | `name`, `force?` (false) | `name`, `file_usages`, `result` |
| `editor.tag_comment` | `name`, `comment`, `file?` | `name`, `comment`, `result` |
| `editor.tag_usages` | `name` | `name`, `files` (`file`, `line`, `name`; at most 2000), `truncated`, `entities` (`entity`, `tags`) |
| `editor.tag_pick` | `entity`, `tag`, `remove?` (false) | `entity`, `tags`, `undo_depth` |
| `editor.tag_unknown` | none | `tables`, `count`, `entities` (`entity`, `unknown`, `redirected`) |
| `editor.tag_cleanup` | none | `count`, `entities`, `undo_depth` |

An edit's `result` contains:

| Key | Meaning |
|---|---|
| `files` | The files the edit wrote. |
| `comments_dropped` | The tables that lost `//` comments. |
| `skipped` | Data files left unchanged because they could not be read or are over 8 MiB. |
| `entities` | The level entities whose tags changed. |
| `renamed` | `[old, new]` pairs. |
| `removed` | The tags that were deleted. |
| `undo_depth` | The undo stack depth after the edit. |

## Error codes

| Code | Meaning |
|---|---|
| `bad_tag_name` | The name is not a valid dotted tag, or a rename target is inside its own branch. |
| `tag_exists` | The name is already declared (add or rename target). |
| `tag_missing` | No table declares the tag, and it is not an implicit parent. |
| `bad_tag_file` | `file` is not a project-relative `*.tags.ron` path, or no table of that name declares the tag. |
| `tag_table_invalid` | A table the edit must rewrite, or any table needed by clean-up, does not parse; fix it by hand first. |
| `bad_tag_comment` | The comment starts with `redirect:`. |
| `tag_in_use` | Delete refused: data files or entities use the tag (pass `force`). |
| `tag_io` | A file could not be written; every file already written is put back. |
| `undeclared_tag` | The picker refuses a tag no table declares. |
| `entity_not_found` | The entity id does not name a live entity. |
| `no_project` | No project is open. |
| `no_tag_tables` | Clean-up refused: the project has no tag tables. |

## Limits

- Only level entities' `TagContainer`s are rewritten. Tags inside other components' fields are not.
- Data files outside the project, and quoted names built at runtime, are not found by the usages
  scan.
- Ability assets match tags by exact name, so redirects do not apply to ability tag checks.
  Rename with `fix_references` so the ability files are updated as well.
- `tags.get`'s `undeclared` list and `tags.validate` follow redirects, so a held old name is not
  undeclared. A container that settled before the registry held those redirects is rewritten to
  the new names on the update where the registry is installed or replaced.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method. The values are illustrative; the table above says what each param takes.
On the command line the same call is `regia agent call <method> '<params json>'`.

```json
editor.tag_tree { "prefix": "Combat", "search": "Fire" }
editor.tag_add { "name": "Combat.Fire", "comment": "ranged attack" }
editor.tag_rename { "name": "Combat.Fire", "new_name": "Combat.Ranged", "redirect": true, "fix_references": true }
editor.tag_delete { "name": "Combat.Ranged", "force": false }
editor.tag_comment { "name": "Combat.Ranged", "comment": "ranged attack" }
editor.tag_usages { "name": "Combat.Ranged" }
editor.tag_pick { "entity": 1, "tag": "Combat.Ranged", "remove": false }
editor.tag_unknown
editor.tag_cleanup
```

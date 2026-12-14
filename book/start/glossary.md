# Glossary: common terms and Regia Engine names

<!-- index: Glossary -->

Game tools share many ideas under different names. This page maps the general term you may already
know to the name Regia Engine uses in the editor, the book and the API, so a search in the
[Command Palette](../user-guide/editor.md) or the book finds the right page. The editor opens this
page from **Help ▸ Glossary**; an agent opens it with `editor.help_open { "topic": "glossary" }`.

## Scenes and objects

| Common term | Regia Engine name | Notes |
|---|---|---|
| Scene, map | **Level** | A saved scene asset (`.level.ron`) loaded into the world, persistent or streamed. |
| Running game state | **World** | The ECS world that holds every live entity, component and resource. |
| Game object, actor, node | **Entity** | An ID that components hang off. It has no behavior of its own. |
| Property bag, data block | **Component** | Data on an entity, edited in the Inspector. |
| Global object, singleton | **Resource** | One value per world, such as the clock or the input state. |
| Update loop, tick function | **System** | A function the schedule runs over matching entities each frame. |
| Behavior, script component | **Script** | A Rust type that implements `Script`, attached to an entity and editable in the Inspector. |
| Template object, reusable asset | **Prefab** | A reusable entity subtree. Instances can override properties. |
| Nested scene, sub-level | **Placed level** | A level placed inside another level as one transformed object, inline or streamed. |
| Layer, visibility group | **Layer** | A named, switchable set of level entities (absent, parked or live). |

## Gameplay

| Common term | Regia Engine name | Notes |
|---|---|---|
| Game rules, match flow | **GameRules** | Spawning, win and lose conditions, and match flow for a level or project. |
| Human participant | **Player** | A local player index or a network connection. |
| Possession, input driver | **Controller** | Drives a character or another controllable entity: `PlayerController` or `AiController`. |
| Movable avatar | **Character** | A capsule-based entity with movement modes: walking, falling, flying and swimming. |
| Camera boom, follow camera | **CameraRig** | Camera behavior (boom, follow, first person, fixed) with blending between rigs. |
| AI point query | **Spatial query** | Generates candidate points or entities, then filters and scores them. |

## Content and look

| Common term | Regia Engine name | Notes |
|---|---|---|
| Shader asset, surface | **Material** | A shader plus its parameters (`.material.ron`). |
| Animation state machine, blend tree | **Anim Graph** | State machines, blend spaces and layers in one asset. |
| Cutscene timeline | **Sequence** | The cinematics timeline asset (`.seq.ron`): named tracks keyed over one master clock, played by a sequence player. |
| Keyframe channel | **Track** | One property animated over time inside a sequence. |
| Timeline event | **Marker** | A named instant on a timeline, fired when playback crosses it. |
| Procedural placement, scatter graph | **Procedural graph** | A node graph (`.pgraph.ron`) that turns rules into placed content. |
| Asset dependency size report | **Size map** | Bytes an asset pulls in, shared versus exclusive. |

## Editor

| Common term | Regia Engine name | Notes |
|---|---|---|
| Scene view, 3D view | **Viewport** | The 3D view with the transform gizmo and selection. |
| Hierarchy, scene tree | **Outliner** | The entity hierarchy of the open level. |
| Properties panel, details panel | **Inspector** | The reflected components of the selection. |
| Asset browser, project window | **Content Browser** | The project's `assets/` folder. |
| Console | **Output Log** | The engine log, filterable. |
| Play mode, play in editor | **PIE** (Play) | Runs the open level inside the editor. |
| Launcher, project manager | **Project browser** | Recent, missing and pinned projects, quick create and quick settings before a project opens. |

## Building and shipping

| Common term | Regia Engine name | Notes |
|---|---|---|
| Asset baking, import for platform | **Cook** | Converts source assets into platform runtime data. |
| Package, archive, bundle | **Pak** | A packaged archive of cooked content. |
| Build and package | **`regia package`** | Cooks, builds and packages a game for one target. |

The engine-wide list of Regia Engine terms, with the spec each one comes from, is in the conventions
document (`docs/04-conventions.md` § 3) of the engine source.

# Getting started: create a project (agents)

Use `project.templates {}` to inspect template ids, gameplay variants, platforms and thumbnails.
Create without opening through `project.new { name, parent?, template?, gameplay?, starter?, platforms?, seat? }`.
Use `editor.new_project { name, path?, template?, gameplay?, starter?, platforms?, seat? }` to create and open;
its compatible result includes `root` and `warning`. Both directory parameter names are accepted as aliases;
conflicting values are refused before writing.

[Project creation](project-creation.md) documents all six choices, defaults, success results and refusal codes.
It also covers CLI flags, terminal prompts and the three editor wizard pages.

Creation is shared through `regia_templates::create_project`; the CLI re-exports the same
`NewProjectRequest`, `CreatedProject` and `NewProjectError` types. Construct requests with
`NewProjectRequest::new(name, template, parent)` or `..Default::default()`; explicit gameplay and starter
choices use `Some(...)`, while omission remains `None` until the descriptor supplies its defaults.

File-write failures restore the target. A successfully created project remains available if opening fails:
the editor returns the created root and an open warning. Runtime seat enforcement, visual gameplay and
first-hour automation are separate workflows; recording a seat in a new manifest does not grant permissions.

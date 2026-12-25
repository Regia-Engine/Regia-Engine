# Playtest

The Playtest window is pinned at the top right of the editor. It is not a dock tab, and it is not modal, so it stays visible while Play is running.

An agent proposes a checklist of manual items and automatic items. Automatic items are checked against the running play world. You mark each manual item.

For a manual item:

- **Works** (Alt+W) records that the item holds.
- **Broken** (Alt+B) records that it does not.
- The note field holds up to 1024 bytes. Leaving the field keeps the note when the item is already Works or Broken.
- **Attach screenshot** (Alt+S) stores the current captured frame next to that item, under the project's `.regia/playtest/` directory. If no frame has been captured, the attach does nothing visible and the item stays as it was.
- **Close** (Alt+Enter) ends the checklist.

The shortcuts apply to the first manual item, and they are ignored while the note field has focus.

When a turn changed the scene or the running code, and the agent asked to be offered a choice, the same window shows three buttons: **Give me a checklist**, **Test it yourself**, and **Skip**. Choosing one answers the agent. None of the three starts Play.

Checklists are kept in the project under `.regia/playtest/`. They are editor notes, not level content. Saving the automatic items as a functional test writes `tests/functional/<id>.functest.ron`, which `regia test` runs with the other functional tests.

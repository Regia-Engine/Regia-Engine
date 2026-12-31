# Saving a shared project

Open the project normally. If someone else has it open for writing, the editor shows their
user name, machine and process ID and opens the project read-only. Choose **Open level…**
to inspect another level while the writer is working. To edit the project, ask the
writer to close their session, then reopen the project. If a local editor process has
already exited, the next editor takes over and displays a notice.

A save records a revision and a checkpoint. If the revision on disk changed while you were
editing, the editor refuses the save and keeps your unsaved edits. In **File → Save level as…**
choose a new project directory to keep the edited level in a separate copy. For changes to
**Project Settings**, choose **Save project as…** on the conflict message. Open the copy
to keep working there, or reopen the original to load its current revision.

A level save publishes the level, edited terrain and dirty tile map in one revision.
If the editor reports a missing tile-map directory, restore that directory and save
again. The strokes stay dirty and the previous checkpoint remains available.

After an interrupted save, reopen the project on the machine that held the lock. The
editor checks the pending record and restores or completes the last commit before editing
resumes. Keep the entire `.regia/guarded/` directory with the working files when backing up
a project's save history.

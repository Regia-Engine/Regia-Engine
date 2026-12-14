# Console Variables

Panel id: `console_vars`.

The **Console Variables** tab lists the console variables your project registers, the same ones the
console line under the Output Log reads (`name`) and sets (`name value`). It shows them in a list order
you choose, lets you park a value without deleting the variable, and says where each current value came
from. Depth: [Editor console (agents)](../../agents/editor-console.md).

## Open it

Choose **View ▸ Panels ▸ Console Variables**, or press Ctrl+Shift+P and pick **Open the Console Variables
tab** (`window.open_console_vars`). An agent brings the tab forward with
`editor.layout_apply {"open": "console_vars"}`.

When the project registers no variables, the tab says so. A project registers them in its editor-side
code (`ConsoleVars::register`), each with a starting value and a line of help.

## Read a row

Each row shows, from left to right:

1. its place in the list;
2. the up and down buttons, which move the variable one place;
3. the name (hover it for the help text);
4. the value field;
5. the **Park** checkbox;
6. where the current value came from: **Registered** (the value it was registered with), **Console** (a
   console line), **Panel** (this tab) or **Agent** (an agent's edit).

## Change a value

Click the value field, type, and press Enter or Tab. The console line reads your value back at once:
typing the variable's name there prints the value and the source `panel`. Escape drops what you typed.

## Park a value

Check **Park** to set the current value aside and put the registered default in force. The variable stays
in the list, its value field is disabled and the row says which default is in force. Clear **Park** to
put the set-aside value back. Setting a value of a parked variable on the console line unparks it.

## Keyboard

Tab moves through each row's controls in order: up, down, value field, Park. Space or Enter presses a
focused button or checkbox.

Console variables are session state: changes are not on the undo stack and are not saved with the
project.

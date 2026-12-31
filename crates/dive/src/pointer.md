Mouse actions
  await cu.move(x, y)           # move to a verified screenshot point
  await cu.click()              # left click at the last move
  await cu.click(element=2)     # center of row [2] of THIS observation, no move needed
  await cu.double_click()
  await cu.right_click()
  await cu.middle_click()
  await cu.wheel("down", 3)     # direction up/down/left/right, integer amount 1-50 (default 3)
  await cu.drag(x, y, modifiers=[])  # destination only, release there
Move first to set the wheel position. Move again before every coordinate click or drag.
Use only visible, enabled rows. A row index is local to the current snapshot. For an explicit
reference, use the full ID (e.g. element="s01234567:2"); an old ID is rejected.
Drag modifiers are a list of distinct lowercase
names from DRAG_MODIFIERS, e.g. modifiers=["shift"].
For hover-routed panes, move inside the intended pane before typing. If hovering
changes the target, end the cell and check the next observation.

Use COORDINATES. The cursor and tree bounds (x,y,width,height) use the same units.
Confirm the intended point in the screenshot. A covered field may still have bounds.
For a verified target, use its center:
    await cu.move(x + width // 2, y + height // 2)
    await cu.click()
If clicking can change the layout or open a popup, end the cell after the click.

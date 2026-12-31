Mouse actions
  await cu.move(x, y)           # move to a verified screenshot point
  await cu.click()              # left click, no arguments
  await cu.double_click()
  await cu.right_click()
  await cu.middle_click()
  await cu.wheel("down", 3)     # direction up/down/left/right, integer amount 1-50 (default 3)
  await cu.drag(x, y, modifiers=[])  # destination only, release there
Move first to set the wheel position. Move again before every click or drag.
All click methods take zero arguments. Drag modifiers are a list of distinct lowercase
names from DRAG_MODIFIERS, e.g. modifiers=["shift"]. Never pass a control index to an action.
For hover-routed panes, move inside the intended pane before typing. If hovering
changes the target, end the cell and check the next observation.

Use COORDINATES. The cursor and tree bounds (x,y,width,height) use the same units.
Confirm the intended point in the screenshot. A covered field may still have bounds.
For a verified target, use its center:
    await cu.move(x + width // 2, y + height // 2)
    await cu.click()
If clicking can change the layout or open a popup, end the cell after the click.

  await cu.key("tab")           # one main key per call
Valid main keys are KEY_NAMES.
Single-key aliases are return for enter and esc for escape. Use left for the left arrow
and pageup for Page Up. Never send a modifier alone. Use separate calls for sequences.
PLATFORM_INPUT
  await cu.type("text")         # focused field, 1-4096 UTF-8 bytes, no NUL
Use type for literal text, punctuation and decimals such as "0.18". A key name like
"enter" in type is literal text. Use await cu.key("enter") to press Enter.

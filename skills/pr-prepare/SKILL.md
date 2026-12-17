---
name: pr-prepare
description: Write the title and text of a pull request from the plan, the change and the recorded evidence.
---
# Prepare a pull request

Write for somebody who does not know this conversation.

- Title: what changes for users or developers, one line, at most 72 characters.
- Text: why it was needed, what was done, what to look at, risks, how to undo it.
- Mention tests only as the runtime recorded them. It adds the exact commit, the checks and the review itself, so do not repeat them.
- No secrets, no private paths, no names of people, no chat quotes.

Hand in `pr_text` with `title` and `body`. You do not push or open anything.

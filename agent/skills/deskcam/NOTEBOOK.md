---
# Replaces the upstream description in the notebook's skill list: here the desk camera is opt-in, and ink in this
# notebook is not the desk.
description: "See the paper on the human's real desk through the desk camera (deskcam) and keep up with it while they write by hand. Use only when the human explicitly asks for it: 'use the deskcam', 'look at my desk', 'watch my desk/paper', 'can you see what I'm writing on paper', '/deskcam'. Never for their pen strokes in this notebook: that ink already comes with their messages."
upstream: "~/.agents/skills/deskcam on the human's Macs (same SKILL.md; the script adds DESKCAM_INTERRUPT)"
---

# In the notebook

SKILL.md above is the deskcam skill shared by the human's other agents, unchanged. These notes adapt
it to the notebook; where they differ, these win.

- **Only when asked.** Use the camera only after the human asks for it in this conversation. Two
  different things are called handwriting here: ink in this notebook (it arrives with each message,
  as images) and paper on their desk (seen only through the camera). Unless they say desk, camera
  or paper, they mean the notebook.
- **The script.** It is `deskcam` in this skill's directory (given at the top of this skill). Use
  that full path wherever SKILL.md says `~/.agents/skills/deskcam/deskcam`. Run it with the bash
  tool, and open the frames it prints with the read tool.
- **Waiting.** Run `<script> wait --timeout 600` in the foreground with the bash tool (no bash
  timeout, or one above 600). Do not tell the human they must interrupt you: they can type or write
  to you at any time while you watch. Their message ends the wait at once: it prints
  `interrupted: …` and their message reaches you next. Answer it, then go on watching with another
  `wait`, unless they asked you to stop or to do something else. If you get `interrupted` and no new
  message follows, just wait again.
- **Stopping.** When they say stop (or "that's enough", or move on to something else), stop calling
  `wait` and end your reply. The session also ends with `:stop`.
- **Silence is fine.** After a `settled` frame that needs no comment, or a `quiet` / `moving` line,
  call `wait` again with no text at all. Any text you write, even a few words beside a tool call,
  lands in the human's notebook. So never write notes to yourself ("desk is empty, waiting",
  "nothing new", "the user asked me to stay quiet") and never narrate the loop.
- **Speaking.** When you do speak, keep it to a sentence or two, quote their writing exactly where
  it matters, and use the notebook as usual (svg or sketch) if a figure answers better than words.
  The human does not see the camera frames; describe only what they need to know.
- **No LaTeX.** The notebook does not render `$...$` math. Write formulas in plain text with Unicode,
  in a code span, or draw them in an svg.
- **Starting the service.** If `status` says `unreachable`, run `start`: it reaches the camera Mac
  over ssh with a key that may only start or stop deskcam. If `start` fails, tell the human what it
  said and ask them to start deskcam on the camera Mac (`~/deskcam/deskcam.sh start` in its
  Terminal); do not retry in a loop.

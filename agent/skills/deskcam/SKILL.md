---
name: deskcam
description: Work alongside the user on whatever is on their desk, seen through the desk camera. Looks at the paper, notebook or object under the camera each time the user pauses. Use when the user invokes /deskcam or $deskcam, or asks you to look at their desk, their notebook, their handwriting, or "what I'm writing".
---

# deskcam

The user has a camera pointed down at their desk. A service called deskcam,
on another Mac on their tailnet, holds the camera. This skill lets you see the
desk and keep up with it while the user works by hand.

Everything goes through one script, in the same directory as this file:

```
~/.agents/skills/deskcam/deskcam <command>
```

| Command | What it does |
|---|---|
| `status` | Says whether the service is up and the camera is giving frames. |
| `look` | Saves the current frame as a JPEG and prints its path. |
| `wait [--timeout 90] [--settle 3]` | Blocks until the desk has moved and then been still for `--settle` seconds, then saves a frame. |
| `page` | Prints the text of the page being written, from deskcam's own OCR. |
| `writing [--from -2h]` | Prints text that was newly written in a time range. |
| `start`, `stop` | Starts or stops the service on the camera Mac, over ssh. |

`look` and `wait` print a file path. Open that file with your image-reading
tool to see the desk. `--small` on either gives a 1024 px frame; the default
is the full frame, which you need for small handwriting.

`wait` prints one line, and its first word tells you what happened:

- `settled <path>`: something changed and the desk is now still. Read the image.
- `quiet: …`: nothing has moved since your last look. Do not look; wait again.
- `moving: …`: the user is still at it. Wait again.

A problem goes to stderr with exit code 2. The two common ones:

- `unreachable`: run `deskcam start`, then `status` again.
- `no frames`: the camera Mac's screen is locked. Ask the user to unlock it.
  You cannot fix this yourself.

## A session

1. Run `status`. Deal with any problem as above.
2. Run `look` and read the image. If the user has not said what they are doing
   or what they want from you, say in a line what you see and ask.
3. Keep up with the desk: run `wait`, and act on its first word. After you
   reply to a `settled`, run `wait` again. Go on until the user says to stop.

How to wait depends on the harness:

- **You can run a command in the background and are woken when it exits**
  (Claude Code): run `wait --timeout 1800` in the background. The user can
  type to you in the meantime. When it exits, act on its output and start
  another.
- **Otherwise**: run `wait` in the foreground with a timeout shorter than your
  command time limit (the default 90 seconds fits most), and call it again when
  it returns. The user cannot type to you while you wait, so tell them once at
  the start that they can interrupt you.

`wait` remembers when you last took a frame, so movement that happened while
you were thinking or talking is not missed.

## What to say

The user is working; you are beside them. Most pauses need nothing from you.

- Speak when there is something worth saying about what is new: an error, an
  answer to a question they wrote down, the next step they asked for, a
  finished piece of work to confirm. Otherwise say nothing and wait again.
- Keep it short. Do not describe the page back to them or repeat what you said
  before.
- If a hand, pen or object covers the writing, or a line stops halfway, wait
  again without comment.
- Follow what they asked for at the start. Someone studying may want hints and
  not answers; someone sketching a design may want questions.
- Keep in mind what was on the page at your last look, so you can tell new
  writing from old. You get a full frame each time, not a diff.

## Text instead of pictures

`page` and `writing` return text that deskcam has already read off the page.
Use them to quote a long passage exactly, or to see what was written earlier
today. They lag the camera: deskcam reads a page only after its own gate
decides there is new handwriting. They also miss what the picture shows, such
as diagrams and layout. The picture is the source of truth.

## Care

- A frame shows whatever is on the desk. Keep the images on this machine: do
  not upload them or send them to other services.
- While the service runs, the camera is on and deskcam spends a little on its
  own gate and OCR. If you started it with `start`, offer to `stop` it when
  the session ends. If it was already running, leave it: something else, such
  as livebook, may be using it.

# How untypo works

untypo starts your own Bash inside a pseudo-terminal (PTY) and sits between it and your terminal. While Bash waits at a prompt, a small line editor handles your typing and draws suggestions. The rest of the time, bytes pass through unchanged.

## Knowing when Bash is at a prompt

untypo starts Bash with a temporary startup file. It loads your usual files first, then adds hidden markers around `PROMPT_COMMAND`, `PS0`, `PS1`, and `PS2`.

- The markers are `OSC 7337` escape sequences carrying a random 64-bit value per session, so output from another program cannot fake them.
- The same channel reports the current directory, `PATH`, and the names of your aliases and functions.
- On Linux the startup file lives in memory (`memfd`). On macOS, and on kernels without `memfd`, it is a private temporary file that deletes itself when Bash reads it.

## Finding a fix

- **Paths** are matched one directory at a time. untypo keeps the three best partial matches at each step (a beam search), so it can recover from typos in several directories.
- **Commands** are matched against `PATH`, builtins, aliases, and functions.
- **Scoring** is an edit distance where swapped letters and neighbouring keys cost less. Your history breaks ties between commands.
- **Directories** are read in the background with a 30 ms limit while you type and 150 ms on `Tab`. Results are kept for 2 seconds.

## When it steps aside

untypo passes everything straight to Bash when:

- a command is running, including full-screen programs and password prompts
- you press `Tab` with nothing to suggest, or a key it does not handle, until the next prompt
- it is not attached to a terminal, or is called with `-c`
- Bash is older than 4.4
- untypo hits an internal error, for the rest of the session

## Limits

- It corrects command names and paths, not subcommands or options (`git stauts` gets no suggestion).
- It offers no typo fixes in directories with more than 5,000 entries, or ones it cannot read.
- Command names starting with `_` are not reported by Bash. They are never corrected once you type past them.
- Earlier words that are often not paths, such as a `grep` pattern, are not corrected.
- Commands you start with a space are never suggested from history.

For the code layout and the rules it follows, see [AGENTS.md](../AGENTS.md) (in Turkish).

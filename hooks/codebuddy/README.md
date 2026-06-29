# CodeBuddy Code Hook

This directory contains RTK integration files for [CodeBuddy Code](https://cnb.cool/codebuddy/codebuddy-code).

## How it works

RTK installs a `PreToolUse` hook into `~/.codebuddy/settings.json`. When CodeBuddy Code
runs a Bash tool, the hook intercepts the command and rewrites it to use `rtk`, reducing
LLM token consumption by 60-90%.

## Setup

```bash
rtk init -g --agent codebuddy
```

## Files

- `README.md` — this file (hook format + protocol notes)
- `~/.codebuddy/CODEBUDDY.md` — slim RTK awareness instructions, generated at
  install time from the shared `hooks/claude/rtk-awareness.md` template (no
  per-agent copy is shipped in this directory)

## Hook format

CodeBuddy Code uses the same `PreToolUse` JSON protocol as Claude Code:

```json
{
  "tool_name": "Bash",
  "tool_input": { "command": "git status" }
}
```

The hook responds with:

```json
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "updatedInput": { "command": "rtk git status" }
  }
}
```

## Protocol stability

CodeBuddy Code is an independent product (hosted at
[cnb.cool/codebuddy/codebuddy-code](https://cnb.cool/codebuddy/codebuddy-code)),
not a Claude Code fork or wrapper. The `PreToolUse` JSON shape (`tool_name` +
`tool_input.command`) is the only contract this hook depends on, and it is a
stable subset of the protocol both agents share. If Claude Code evolves its
own `settings.json` schema or hook payload, CodeBuddy Code's format is not
guaranteed to follow — RTK treats them as separate integrations and will
track each independently. The hook deliberately reads only the `command`
field and ignores unknown keys, so additive changes on either side do not
break the rewrite.

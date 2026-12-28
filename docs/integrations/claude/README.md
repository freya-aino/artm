# Claude Code

Claude Code runs hooks at lifecycle points, which is all a shim needs. Add these
to your Claude settings (`~/.claude/settings.json`), where `<event>` names the
point:

```json
{
  "hooks": {
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "[ -z \"$ARTM_AGENT\" ] || artm agent working" }] }],
    "Notification":     [{ "hooks": [{ "type": "command", "command": "[ -z \"$ARTM_AGENT\" ] || artm agent waiting" }] }],
    "Stop":             [{ "hooks": [{ "type": "command", "command": "[ -z \"$ARTM_AGENT\" ] || artm agent done" }] }]
  }
}
```

Three facts, each one reported by the thing that knows it: a prompt was
submitted, so it is working; it asked for a person, so it is waiting; it stopped,
so it is done. None of them is inferred, so none of them passes `--derived`.

Outside an artm pane `$ARTM_AGENT` is unset, and `artm agent` itself would exit
1 with a sentence saying so, which Claude Code shows as a failed hook. The
`[ -z "$ARTM_AGENT" ] ||` guard skips the call there, which is what makes these
hooks safe to leave configured everywhere.

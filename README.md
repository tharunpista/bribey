# ceo-agent

A small CEO agent for Claude Code. It takes one goal, cuts it to the smallest version, delegates to existing agents, verifies their evidence, and reports in under 10 lines.

## Files
- `agents/ceo.md`: the agent definition (the only instruction file the agent loads).
- `preferences.md`: short, user-editable preferences, read at the start of each run.
- `checks/check_ceo.py`: fails if the agent loses a required rule or section.

## Use
1. Check the agent: `python3 checks/check_ceo.py`
2. To install it for Claude Code, copy `agents/ceo.md` to `~/.claude/agents/ceo.md`. This is not done yet; it needs your approval.

## Not included (on purpose)
- No daemon, scheduler, UI or agent factory.
- No automatic deletion of agents, hooks or data. Deletions are proposed, never done.
- No self-learning. Preferences change only when you correct them.

## Known gaps
- Not yet run on a real goal. The first real test is the next step.
- The check verifies structure, not behavior.

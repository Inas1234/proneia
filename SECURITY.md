# Security

## Reporting a vulnerability

Please report security problems privately through GitHub:
**Security → Report a vulnerability** on this repository. Don't open a public
issue for them. You should get a reply within a week.

## What Proneia can do on your machine

Proneia is a coding agent. It runs the commands a model writes, so treat it
like any tool that executes code as your user.

- **Shell commands run unsandboxed, as your user.** Checkpoints roll back
  files in the working tree, but they can't undo what a command did elsewhere:
  network calls, files outside the repo, `git push`, deploys.
- **Approvals.** By default Proneia asks before irreversible steps, and those
  never run inside a multi-step chain. `--yolo` and `proneia bench` turn
  approvals off; use them only inside a VM or container.
- **Plugins** are separate processes with your user's full access. Install
  only plugins you trust.
- **Credentials** (API keys, OAuth tokens) are stored in
  `~/.proneia/auth.json`, written atomically and readable only by you on
  Unix (`0600`). Environment variables such as `ANTHROPIC_API_KEY` are used
  when set.
- **Prompt injection.** Files, web pages and command output the model reads
  can contain instructions. A model can follow them, so be careful with
  untrusted repositories and with `fetch`, `search` and `screenshot` steps.

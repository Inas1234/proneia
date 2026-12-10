---
name: skill-builder
description: Create a new skill or improve an existing one. Use when the user asks to make, write, save or update a skill, or wants Prometheus to remember how to do a kind of task next time.
---

# Building a skill

A skill is a folder holding a `SKILL.md`: YAML front matter, then Markdown
instructions. Prometheus lists every skill's name and description in its
system prompt and loads the body only when a task fits. So the description
decides *when* a skill is used, and the body decides *how well* the task goes.

## Where skills live

- This project: `.prometheus/skills/<name>/SKILL.md`. The default; it can be
  committed with the project.
- Every project of this user: `~/.prometheus/skills/<name>/SKILL.md`. Use it
  only when the user asks for a personal or global skill.
- `.claude/skills/<name>/SKILL.md` in the project is read too, so skills
  written for Claude Code work unchanged.

A project skill overrides a user skill of the same name.

## Steps

1. Work out what the skill is for: the kind of task, what triggers it, and
   what a finished result looks like. If the request leaves that unclear,
   ask the user one short question before writing. If this conversation
   already did the task, take the steps, exact commands and pitfalls from it.
2. Look at what exists: `ls .prometheus/skills` (and `~/.prometheus/skills`
   for a global one). To update a skill, `read` its `SKILL.md` first and
   change it with `edit`.
3. Pick the name: lowercase letters, digits and single hyphens, at most 64
   characters, saying what it does (`release-crate`, `add-migration`). The
   folder is named exactly like `name`.
4. Write `SKILL.md` and, in the same chain, check it with a `read` whose
   `contains` lists `name: <name>` and its main headings.
5. Put long reference material (API notes, templates, checklists) in extra
   files next to `SKILL.md`, such as `reference.md` or `templates/`, and say
   in `SKILL.md` when to read each one. Scripts it runs go in `scripts/`.
6. Prove Prometheus finds it: `{"do": "skill", "name": "<name>"}` with an
   `expect` that `contains` its first heading.
7. Tell the user where it is and what will make it trigger.

## Front matter

```markdown
---
name: release-crate
description: Publish a new version of a crate in this workspace. Use when the user asks to release, publish or bump the version of a crate.
---
```

- `name` (required): the folder's name.
- `description` (required): one or two sentences, at most 1024 characters, on
  one line. Say what the skill does AND when to use it, in the words a user
  would actually type. This line is all the model sees before loading the
  skill: a vague description means the skill is never used. Quote it with
  `"..."` when it contains `: `.

## Body

- Write for a capable engineer who lacks this project's context. Say what to
  do, in order, and why when it is not obvious. Skip what any good engineer
  already knows.
- Give exact commands, paths and the output they print. Prometheus predicts
  every step's result, so "run `cargo test -p foo`; it prints
  `test result: ok`" is worth far more than "run the tests".
- Name the traps: what went wrong before and how to spot it early.
- End with how to check the work is done.
- Keep it under about 300 lines; move the rest into extra files.
- Never put secrets, tokens or personal data in a skill.

## Example

```markdown
---
name: add-migration
description: Add a database migration to this service. Use when the user wants a new table, column or index, or says "migration".
---

# Add a migration

1. `ls migrations/` and take the next number; files are `NNNN_<what>.sql`.
2. Write the up migration and the matching `-- down` section in one file.
3. Run `make migrate-test`; it prints `migrations ok` and exits 0.
4. Regenerate the models: `make models`; `git diff --stat` shows only
   `models/` and the new migration.

Trap: never edit an applied migration. Add a new one instead.
```

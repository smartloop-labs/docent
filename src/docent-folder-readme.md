# .docent

This folder is for [Docent](https://smartloop.ai/docs/intro/), Smartloop's local-first coding agent for the terminal. It links this project to Docent, and it holds the skills Docent uses here.

## What's in it

- `skills/` holds this project's skills, as `skills/<name>.md` or `skills/<name>/SKILL.md`. Each one tells Docent how this project does something: how to run its tests, say, or how to add an endpoint. Commit them, so everyone who runs Docent here gets them. Docent writes one when you ask it to remember how to do something.
- `manifest.json` records which Smartloop project this folder is linked to on this machine. It is per machine, so `.gitignore` keeps it out of git.
- `README.md` is this file. Docent writes it once, when the folder is first linked. Edit it or delete it as you like.

Conversations, the cache, and what you've asked Docent to remember stay on your machine, under `~/.docent/`. None of it is kept here.

## Get Docent

macOS and Linux:

```sh
curl -fsSL https://smartloop.ai/install | sh
```

Windows (PowerShell):

```powershell
irm https://smartloop.ai/install.ps1 | iex
```

Then run `docent` in the project's folder.

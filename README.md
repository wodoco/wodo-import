# wodo-import

[![Release](https://img.shields.io/github/v/release/wodoco/wodo-import)](https://github.com/wodoco/wodo-import/releases)
![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-informational)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Convert a **Jira** project, **Linear** team, **Asana** project, or **Trello** board into a `wodo-space-export-v2` archive — the ZIP format the [Wodo](https://wodo.co) import wizard accepts. The format is [published and documented](https://wodo.co/export-format), so you can read it, inspect it, or build your own tooling against it.

You run it yourself, so your API token never leaves your machine. Point it at a project, get a ZIP, and upload that through Wodo's importer — or inspect and transform the archive first; it's just JSON + attachments.

> Prefer one click? Wodo also has an **in-app importer** — paste an API key and it fetches the project for you. This tool is the path for when you'd rather your token never touch Wodo's servers at all. Both finish at the same reviewed, people-mapped import step. See [Importing from Jira, Linear, Asana & Trello](https://wodo.co/learn/jira-and-linear/).

## Demo

![A wodo-import run: fetch, convert, write the ZIP](https://wodo.co/learn/import-export/wodo-import-terminal.gif)

## Install

Grab a prebuilt binary from [Releases](../../releases) — **Linux (x86-64, aarch64)**, **macOS (Apple Silicon)**, and **Windows (x86-64)**.

Or install with Cargo:

```sh
cargo install --git https://github.com/wodoco/wodo-import
```

Or build from source:

```sh
cargo build --release      # → target/release/wodo-import
```

## Usage

Credentials are read from the environment, never passed as flags. **Read-only access is enough** for every source — the tool only reads.

### Linear

Create a personal API key under **Linear → Settings → Security & access → Personal API keys**.

```sh
export LINEAR_API_KEY=lin_api_xxxxxxxx
wodo-import linear --team WMT          # → WMT-export.zip
```

| Flag | Purpose |
|------|---------|
| `--team` (required) | Linear team key, e.g. `WMT` |
| `--out` | Output path (default `{team}-export.zip`) |
| `--dry-run` | Fetch + convert + report, but don't write the ZIP |
| `--seed-page-size` | First GraphQL page size before auto-tuning (default 10) |
| `--complexity-target` | Target per-page GraphQL complexity (default 8000) |
| `--max-page-size` | Hard cap on page size (default 250) |
| `--base-url` | GraphQL endpoint (default Linear's) |

### Jira

Generate an API token at <https://id.atlassian.com/manage-profile/security/api-tokens>. **Jira Cloud only** (not Server / Data Center).

```sh
export JIRA_EMAIL=you@example.com
export JIRA_API_TOKEN=xxxxxxxx
export JIRA_BASE_URL=https://your-domain.atlassian.net
wodo-import jira --project MTR         # → MTR-export.zip
```

| Flag | Purpose |
|------|---------|
| `--project` (required) | Jira project key, e.g. `MTR` |
| `--base-url` | Jira Cloud base URL (or `JIRA_BASE_URL`) |
| `--out` | Output path (default `{project}-export.zip`) |
| `--dry-run` | Fetch + convert + report, but don't write the ZIP |
| `--page-size` | Issues per `/search/jql` page |

### Asana

Create a Personal Access Token under **Asana → Settings → Apps → Developer apps**.

```sh
export ASANA_ACCESS_TOKEN=xxxxxxxx
wodo-import asana --project https://app.asana.com/0/1201234567890/list   # → asana-{gid}-export.zip
```

| Flag | Purpose |
|------|---------|
| `--project` (required) | Project URL (`https://app.asana.com/0/{gid}/…`) or numeric gid |
| `--out` | Output path (default `asana-{gid}-export.zip`) |
| `--dry-run` | Fetch + convert + report, but don't write the ZIP |
| `--page-size` | Records per page (1–100) |
| `--base-url` | API base URL (default Asana's) |

### Trello

`TRELLO_API_KEY` is an application (Power-Up) key from <https://trello.com/power-ups/admin>; the token is a read-only grant against it:

```sh
export TRELLO_API_KEY=xxxxxxxx
# open https://trello.com/1/authorize?expiration=1day&scope=read&response_type=token&key=$TRELLO_API_KEY
export TRELLO_API_TOKEN=xxxxxxxx
wodo-import trello --board https://trello.com/b/abc123xy   # → trello-{board}-export.zip
```

| Flag | Purpose |
|------|---------|
| `--board` (required) | Board URL (`https://trello.com/b/…`), shortLink, or id |
| `--out` | Output path (default `trello-{board}-export.zip`) |
| `--dry-run` | Fetch + convert + report, but don't write the ZIP |
| `--page-size` | Cards per page |
| `--base-url` | API base URL (default Trello's) |

### Then import it into Wodo

The tool writes a ZIP; Wodo does the rest:

1. Run the command above to produce the export ZIP.
2. In Wodo, go to **Settings → Import** and upload the ZIP (chunked and resumable).
3. **Review before anything happens** — a preview of every item, document, comment, and attachment, plus a people-mapping table showing who matches a current member.
4. Approve, and land in your new space.

Full walkthrough: [Importing from Jira, Linear, Asana & Trello](https://wodo.co/learn/jira-and-linear/).

## What carries over

- **Issues, tasks, and cards → items**, with **numbers intact** where the source has them (`WMT-13` stays 13, a Trello card keeps its number; Asana tasks aren't numbered, so they're numbered fresh in display order) and **multiple assignees** (users and teams).
- **Workflow states → a Status label** — Jira and Linear states, Asana sections, Trello lists; "done" / "canceled" states become **completion states** automatically.
- **Priority, type, components, and labels → Wodo labels.** A Linear **label group** (say "Complexity" with Low / Medium / High) becomes a label with those exact values; ungrouped labels, Asana tags, and Trello labels collect under a single label. Dropdown-style custom fields (Asana enum fields, Trello dropdowns) become labels of their own.
- **Story points / t-shirt sizes → an ordered `Estimate` label.**
- **Structure** — Asana subtasks become **sub-items**, Asana milestone-tasks become **Wodo milestones**, dependencies become **blocked-by** links, and Trello checklists land as **task lists** in the item's description.
- **Comments** (threaded where the source threads them), with original authors — or an author-name snapshot when a user can't be matched.
- **Rich text** — headings, lists, code, tables, callouts, links, and inline images — rebuilt in Wodo's editor (Jira's ADF, Linear's and Trello's Markdown, Asana's HTML alike). Link-only attachments collect in a **Links** section on the item.
- **Attachments**, downloaded and restored.
- **Milestones and cycles / sprints**, with dates preserved.

Creation and update timestamps are kept wherever the source exposes them.

## What doesn't carry over

A few things are dropped on purpose — Wodo's model is simpler than Jira's — and every one is surfaced as a warning in the import preview before anything is created:

- **Jira, Linear, Asana, and Trello**, for now — new sources land here first (see [Contributing](#contributing)).
- **Jira Cloud only** — Server / Data Center isn't supported.
- **One value per label per item.** An issue with two components — or a card with three Trello labels — keeps the first and **flags the rest**, rather than guessing.
- **Custom fields mostly don't map.** Asana enum fields and Trello dropdowns become labels, as above; every other custom field — a number, a date, a text field, and *all* Jira custom fields — is dropped, counted in a preview warning. (The same idea modeled in Linear as a label group *does* come across.)
- **People who don't match** a current member keep their names on comments, but their assignments are dropped rather than guessed. Trello never exposes member emails, so expect to do that matching in the import preview's mapping table.
- Per-source small print: Trello's **due-complete** checkmark isn't carried (completion follows the Status value), and comments or attachments on an Asana **milestone-task** are dropped — Wodo milestones don't hold them.

## Privacy

Why this is a separate tool you run yourself:

- Your API token is read from the environment — never passed as a flag, never written to the ZIP, never logged.
- The only network calls are to the tracker you're importing from (and the attachment URLs it returns). Nothing is sent to Wodo, and there is no telemetry.
- The output is a plain ZIP of JSON + attachments on your disk. Inspect it, diff it, transform it — then upload it to Wodo yourself when you're ready.

## Verifying your download

Each release includes a `SHA256SUMS` file. After downloading a binary:

```sh
sha256sum --check SHA256SUMS      # Linux
shasum -a 256 --check SHA256SUMS  # macOS
```

Or skip the prebuilt binaries entirely and build from source (above) — the whole tool is in this repo.

## Layout

- **`crates/wodo-interop`** — the pure conversion library: external-tracker → `SpaceExport`, the export types + ZIP packaging, and Markdown → Yjs encoding.
- **`crates/wodo-import`** — the CLI in this README.

## Contributing

New sources land here first. If you want GitHub Issues, Basecamp, or another tracker, the seam is small and self-contained: a converter takes the source's data and returns a `SpaceExport`. Everything downstream — ZIP packaging, Markdown → Yjs, the import preview — already lives in `crates/wodo-interop`.

- Read an existing converter (`jira`, `linear`, `asana`, `trello`) as a template.
- Open an issue describing the source's API and what maps to what.
- PRs welcome.

## License

Licensed under either of [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.

# ckan

A terminal kanban board for the Claude Code sessions you have running across
tmux panes. The name is short for **C**laude **KAN**ban — it has nothing to do
with [CKAN](https://ckan.org), the open data portal.

If you keep several Claude Code sessions open at once — one refactoring, one
writing tests, one you started an hour ago and forgot about — `ckan` gives you
the one thing tmux does not: a single screen showing which of them are working
and which are waiting on you.

![The board](docs/img/board.png)

Three columns, nine swimlanes. The **columns** are automatic: `ckan` reads each
pane's state from tmux and moves cards between *in progress* and *waiting* on
its own. The **swimlanes** are yours — group panes by project, by priority, by
whatever you like.

## Install

Homebrew and the `.deb` pull in tmux automatically.

### Homebrew (macOS & Linux)

Installs from the tap:

```bash
brew install JavierAbrego/tap/ckan
```

Upgrade to the latest release with:

```bash
brew upgrade JavierAbrego/tap/ckan
```

### Debian / Ubuntu

Download the `.deb` from the [Releases page](https://github.com/JavierAbrego/ckan/releases) and install it — the `./` is required so apt treats it as a local file (see the Releases page for the exact filename):

```bash
sudo apt install ./ckan_<version>_amd64.deb
```

On systems with an older apt (< 1.1) that cannot install a local file, use `dpkg` instead:

```bash
sudo dpkg -i ckan_<version>_amd64.deb
```

### Build from source

```bash
git clone https://github.com/JavierAbrego/ckan.git
cd ckan
cargo build --release
install -m755 target/release/ckan ~/.local/bin/ckan
```

### Run it

However you installed it, run it **inside tmux**:

```bash
ckan
```

It works best in a window of its own:

```bash
tmux new-window -n kanban ckan
```

## Why

tmux tells you a pane exists. It does not tell you that the session in window 5
finished twenty minutes ago and has been idle ever since, or that the prompt you
meant to send to the API session went to the frontend one.

`ckan` answers three questions at a glance:

- **What is running right now?**
- **What is waiting for me, and for how long?** — the longest-waiting card sorts
  to the top, and anything idle for over an hour is flagged.
- **What did I mean to do next?** — each pane carries two notes, *what I'm
  doing* and *what I expect next*, so returning to a session after an hour does
  not start with "…where was I?"

## Requirements

- tmux (developed against 3.5a)
- git, for the Jira board: it creates a worktree per story and pushes its branch
- [`gh`](https://cli.github.com), logged in, for the Jira board: it opens the
  pull request when a session signals it is done. Everything else works without
  it, and ckan says so at startup instead of when you have already finished
- Rust 1.75 or newer, only if you build from source

## The workflow

The board is built around one loop: **write a prompt → send it to a session →
watch it move across the board.**

### 1. Write prompts before you need them

Press `n` to open a full-screen editor and write a prompt. It stays in the
**TODO** column until you use it, so you can draft work in advance instead of
composing it under pressure in a live session.

![Editing a prompt](docs/img/prompt-edit.png)

### 2. Send it to a session

Press `s` on a prompt and pick a destination. Panes in the prompt's own
swimlane are listed first and marked `▸`; within each group, sessions that are
waiting for you come before ones that are busy.

![Choosing a destination](docs/img/send.png)

The prompt is typed into the target pane and `ckan` jumps you there — **without
pressing Enter**. You read it in place and send it yourself. That is deliberate:
typing into the wrong live session is the one mistake this tool should never
make on your behalf.

### 3. Follow it across the board

Once Claude starts working, the card moves to **IN PROGRESS**. When it finishes
and needs you, it moves to **WAITING** with a timer. Press `enter` on any card to
jump straight to that pane.

### Notes: what you're doing, what comes next

Press `e` on a pane to record two lines — `▸` what you are doing, `↳` what you
expect next. A note untouched for more than an hour is labelled with its age, so
you can tell at a glance which notes still reflect reality.

## Keys

| Key | Action |
|---|---|
| `←` `→` `↑` `↓` | Move between columns and cards (`h` `j` `k` `l` also work) |
| `J` / `K` | Move the whole swimlane down / up (also `Shift`+`↓`/`↑`) |
| `1`–`9` | Send the selected card to that swimlane |
| `R` | Rename the swimlane |
| `n` | New prompt |
| `e` | Edit — the prompt in TODO, or the note on a pane |
| `d` | Delete the selected prompt |
| `y` | Copy the prompt to the clipboard |
| `s` | Send the prompt to a pane |
| `enter` | Jump to the pane |
| `r` | Refresh now |
| `?` | Help |
| `q` | Quit |

![The help screen](docs/img/help.png)

## Jira

`ckan` can read the stories of the Jira Cloud projects you work on. Configuration
lives in `~/.config/ckan/config.toml` (or `$XDG_CONFIG_HOME/ckan/config.toml`):

```toml
[jira]
url = "https://your-site.atlassian.net"
email = "you@example.com"
token = "your-atlassian-api-token"

[[mapping]]
jira_project = "YOURPROJECT"
repo = "/path/to/the/repo"
```

`url` must start with `https://`. The credential travels as a `Basic` header,
which is reversible, so an `http://` site would put your API token on the wire in
clear text; `ckan` refuses to start rather than let that happen, and there is no
flag to override it.

`jira_project` accepts either the project key (`RM`) or its name
(`revolucionmusic`); `--jira-check` prints the key it resolved to when the two
differ. A value that matches no project is reported as an error, not as an empty
project.

Each Jira project maps to exactly one repo, and each repo to exactly one
project. A duplicate on either side is a configuration error.

Create the API token at
[id.atlassian.com](https://id.atlassian.com/manage-profile/security/api-tokens).
The file holds a credential, so restrict it: `chmod 600 ~/.config/ckan/config.toml`.

`url`, `email`, and `token` can be overridden with `CKAN_JIRA_URL`,
`CKAN_JIRA_EMAIL`, and `CKAN_JIRA_TOKEN` if you would rather not keep them on
disk.

Check that it all works with:

```bash
ckan --jira-check              # every mapped project
ckan --jira-check YOURPROJECT  # just one
```

The project argument accepts either form too, so `ckan --jira-check RM` works
even though the file says `revolucionmusic`.

It prints the account it authenticated as and the stories of each mapped
project, and checks that each mapped repo exists and is a git repository. It
needs neither tmux nor a terminal, so it is the place to debug credentials when
something looks wrong. If one project fails it reports it and carries on with
the rest. The token is never printed, not even partially.

Run `ckan --help` for the full list of flags.

Without the flag, `ckan` behaves exactly as it always has: the board never reads
this file, so a missing or broken config cannot stop it from starting.

### The Jira board

```bash
ckan --jira
```

opens the same swimlane board over your Jira projects instead of your tmux
sessions: one swimlane per mapped project, one card per story. Plain `ckan`
keeps its manual swimlanes untouched; the two are separate boards, not a mixed
one.

The keys are the ones you already know — arrows to navigate, `q` to quit, `?`
for help — plus `r` to reload from Jira and `s` to start a story. There is no
background polling: the board is fetched once at start and again whenever you
press `r`.

Each card shows the story key, the real name of its Jira state in brackets, and
the state of the pane working on it:

```
RM-11  [In Progress]
Migrar la portada a la API nueva
⏳ working  0:2.1
```

Stories are grouped into the three existing columns by the **name** of their
state:

| Column | Jira states |
|---|---|
| TODO | `To Do`, `Backlog`, `Open`, `New`, and any state ckan does not know |
| IN PROGRESS | `In Progress`, `In Dev`, `In Development` |
| WAITING | `Blocked`, `In Review`, `Review`, `Code Review`, `Waiting` |

Stories in a done state are not shown: this is a board of live work, not the
full history of a project. A state ckan does not recognise lands in TODO rather
than being dropped — a story you cannot see is worse than one in the wrong
column.

The grouping is by state name and not by Jira's `statusCategory` on purpose.
Measured against two real projects, `Blocked`, `In Review`, and `To Do` all
share the category `new` in one of them, so grouping by category would collapse
exactly the states the board needs to tell apart; and the category of a given
state is not consistent across projects, with `In Review` being `indeterminate`
in one and `new` in the other. The category is used for one thing only:
recognising work that is done, since the *name* of that state is configurable.

The column headers stay generic because a column groups several states and each
project has its own workflow, so one row of headers cannot name them all. The
exact state of every story is on its own card.

A project that fails to load keeps its swimlane, with the reason on its bottom
border, so one broken project does not hide the rest. Without a config or with
bad credentials, `ckan --jira` explains what is wrong and exits instead of
opening an empty board.

### Starting a story

Pressing `s` on a story asks first, showing the exact worktree path, the branch
and the target state. Only `y` goes ahead; any other key cancels and nothing is
created. It is not `Enter` on purpose: `Enter` already jumps to a pane on the
session board, and the same key should not mean both "jump somewhere" and
"create directories and move cards in Jira".

Three things then happen, in this order:

1. a **worktree** next to the repo — `<repo>-<key>` on branch `feat/<key>`,
   branched from the remote main branch, the same convention as a hand-made one;
2. a **tmux pane** split into the current window, with a Claude session running
   in that worktree and told which story it is on;
3. the **card moves** to the first in-progress state the project's workflow
   offers (`In Dev`, `In Development` or `In Progress` — the name is per
   project).

The order is not arbitrary. A worktree can be removed and a pane killed, but a
Jira transition leaves a permanent entry in the card's history, so the
irreversible step goes last. If something fails halfway, **only local work is
undone**: a failed pane removes the worktree and the branch and never calls
Jira, while a failed transition keeps both, because destroying a valid worktree
and a running session over a network error would be worse than moving the card
by hand. The message always says what was done and what was not.

The focus stays on the board, so you can watch the card move to its new column
without pressing `r`. Starting the same story twice reuses its worktree and its
pane instead of opening a second one, and a story already in progress is not
moved again — a redundant transition still writes to the card history.

The pane working on a story is looked up in a registry ckan writes when it opens
the pane, under `$XDG_STATE_HOME/ckan/assignments.json`. Entries whose pane no
longer exists are dropped when the board loads. For panes you opened yourself,
the board falls back to matching the story key in the window name or the pane
title.

### Finishing a story

When a session signals it is done, ckan closes the story for you, in this order:

1. **`git push`** of the worktree branch;
2. **`gh pr create`**, ready for review and *not* a draft — a draft cannot be
   approved;
3. the **card moves** to the first review state the project's workflow offers
   (`In Review`, `Review` or `Code Review`);
4. **one comment** on the card with the pull request URL.

The pull request is titled `<KEY>: <story summary>` — the key first, because
that is how the team finds it coming from Jira — and its body is the link to
the story and nothing else. The description already travels with the session as
`.ckan/story.md`, and a second copy would drift the moment somebody edits the
story in Jira.

**ckan never commits for you.** If the worktree has uncommitted changes it says
so and stops: nothing is pushed and the card is not moved. Deciding which files
go into somebody else's commit is the worst kind of automation, so commit in
that session and signal done again.

The order is local-first, same as starting a story. **If the pull request cannot
be created, the card is not moved either**: a card sitting in In Review with no
pull request sends the team to review something that does not exist, while a
card left in In Progress with a warning only asks you to try again. The message
says what was done and what was not — including whether the branch made it to
the remote.

**To retry after a failure, press `c` and then signal done again, in that
order.** Reading the signal consumes it and switches continuous mode off, so a
fresh `done` on its own is read by nobody; and pressing `c` re-arms the mode by
discarding any stale signal, which would throw away a `done` you just wrote.
The failure message on the status bar says this, so you do not have to remember
it.

Two failures leave the outcome **unknown** rather than failed: `gh` exiting
cleanly without printing a URL, and `gh` not answering within 60 seconds (it is
killed, so a hung `gh` never freezes the board). In both cases a pull request
may exist, so the message says `PR UNCONFIRMED · check GitHub before retrying`
instead of claiming there is none — retrying blindly could open a second one.

If your project has no review state, the pull request is created anyway and the
comment is written; the status bar tells you the card stayed put. No state is
ever invented, the same rule the blocked flow already follows.

Signalling done twice does not open a second pull request: ckan asks GitHub
first and reuses the one that is already there.

A published story is marked **`⇧ PR open`** on its card, and stays marked once
the pane is gone: the status bar is overwritten on the next refresh, so the card
is the only trace that lasts. It says `PR open` rather than `in review` because
the pull request is what is certain — the card may have failed to move. Pressing
`c` on that session clears the mark, since the story is being worked on again.

When several sessions finish in the same refresh the bar aggregates them, and it
counts what failed apart from what was published: `1 published · 1 FAILED`, never
`2 published`. The detailed message of a failure is destroyed when its signal is
consumed, so that count is the only place it is reported.

The base branch is the one your remote calls its default, asked repo by repo
(`git symbolic-ref refs/remotes/origin/HEAD`). It is not assumed to be `main`.

All of this needs [`gh`](https://cli.github.com) installed and logged in. ckan
checks at startup, when you open the Jira board — not when you have just
finished a story and the only step left is the one it cannot take. If `gh` is
missing the board opens anyway: everything else works without it.

### A session that has been waiting a minute

The `✳ waiting for you` mark is **local**: it lives in tmux, on your screen. A
session that finishes a stretch of work and stops to ask you something leaves no
trace at all on its card, so anybody looking at Jira has no way of knowing there
is finished work waiting on an answer.

So after **one minute** in `waiting for you`, ckan writes to that session and
asks it to put, in one sentence written for a person, what it needs from you in
order to continue. The session writes that sentence to its signal file; ckan
reads it on the next refresh, **moves the card to `Blocked`** and **comments the
sentence** on it — the same path a session takes when it signals `blocked` on its
own.

This happens **whether or not continuous mode is on**. With `c` on, the nudge
usually gets the session moving again well before the minute is up, so only the
ones genuinely waiting on you reach it; with `c` off, this is the only notice
that ever leaves your screen.

**It is asked once per stop**, not every refresh, and it is armed again as soon
as the session goes back to work — so a second stop gets its own notice.

**ckan never reads the session's screen.** A `capture-pane` returns Claude
Code's interface — boxes, spinners, half-drawn output — and can carry internal
addresses, tokens or stack traces along with it. Jira is where your teammates
read: nothing gets published there that was not written to be published. The
session writes the sentence; ckan only carries it.

## Where state lives

Swimlanes, prompts, and notes are stored in `~/.local/state/ckan/board.json`
(or `$XDG_STATE_HOME/ckan/` if you set it).

State is keyed by tmux's **pane id** (`%17`), not by position (`0:2.1`), so
your notes and swimlane assignments survive reordering windows. When a pane
closes, its entry is dropped.

## Known limitations

Worth knowing before you rely on it.

**Session state is read from the pane title.** Claude Code writes `✳` when idle
and a braille spinner while working, and `ckan` classifies on that. It is
presentation, not a stable API: if a future version changes the format, every
card lands in the wrong column. The patterns are isolated at the top of
`src/tmux.rs` so fixing it is a one-line change.

**Jira reports invalid credentials as an empty result.** Searching with a
revoked token answers `200` with zero issues instead of `401`, which is
indistinguishable from a project that has no stories. `ckan` therefore checks
the credentials against a different endpoint before listing anything, so
`--jira-check` says the token was rejected rather than claiming the project is
empty.

**Jira also reports an unknown project as an empty result.** Searching a project
key that does not exist answers `200` with zero issues, exactly like a project
with no stories, so a typo in `jira_project` would otherwise look like an empty
board. `ckan` resolves every project before listing it and reports an unknown
one as a failure instead of as zero stories.

**Timers start at zero when you launch the board.** tmux does not record when a
pane last changed title, so transitions have to be observed live. Close and
reopen `ckan` and the counters restart — swimlanes and notes persist, timers
do not.

**Clipboard goes through OSC52.** `y` works over SSH if your terminal supports
it, with `set-clipboard on` or `external` in tmux. The tmux buffer is always
written as a fallback, so `prefix + ]` pastes even when OSC52 does not get
through.

**It wants a wide terminal.** The key bar is a single line of about 130
characters, so below roughly 100 columns it gets cut off on the right, and the
help overlay needs about 46 rows to show its last section. Everything still
works — you just stop being able to read the reminders. Give it a full-width
window.

**macOS binaries are not signed or notarized.** If you download the tarball by
hand, Gatekeeper may block it — allow it under Settings → Privacy & Security, or
run `xattr -d com.apple.quarantine ckan`. Installing through `brew` is not
affected.

## Project layout

| File | Contents |
|---|---|
| `src/tmux.rs` | Everything that talks to tmux, including the state-detection patterns. No other module runs `tmux` |
| `src/worktree.rs` | Everything that talks to git. No other module runs `git` |
| `src/github.rs` | Everything that talks to `gh`. No other module runs it |
| `src/store.rs` | Persistence of swimlanes, prompts, notes, and the story/pane registry |
| `src/app.rs` | In-memory state, navigation, actions |
| `src/ui.rs` | Rendering and overlays |
| `src/config.rs` | Reading `config.toml`: Jira credentials and project mappings |
| `src/jira.rs` | Everything that talks to the Jira REST API. No other module makes HTTP requests |
| `src/jira_board.rs` | Grouping stories into columns. Pure logic: no network, no drawing |
| `src/jira_check.rs` | The `--jira-check` diagnostic |
| `src/orchestrator.rs` | Sequencing worktree → pane → transition when a story starts, and push → pull request → transition → comment when it finishes. No drawing, no state of its own |
| `tools/` | Development tooling — screenshot generation, not part of the binary |

Source comments are in Spanish; they are the author's working notes. Everything
the user sees is in English.

## Regenerating the screenshots

The images above are captured from the real interface, not mocked up. To rebuild
them after a UI change, from inside tmux:

```bash
./tools/screenshots.sh
```

It builds a throwaway demo scenario in its own tmux window and writes to
`docs/img/`. It never reads your real sessions and never touches your real
`board.json`.

## License

MIT

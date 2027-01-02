# fff

`fff` is a fast shell-oriented companion to [`fff.nvim`](https://github.com/dmtrKovalenko/fff.nvim).

Current modes:

- `fff files`: inline file picker
- `fff history`: inline shell history picker
- `fff ...`: grep-like CLI search by default

This repo is currently a standalone Rust CLI nested inside the dotfiles repo while it is being developed.

## Demo

History search selecting a prior `nix build ...` command:

https://github.com/user-attachments/assets/3d3f86f2-3403-44c1-8683-52f956c5952c

## Build

### With Nix

```sh
nix develop -c cargo build --release
```

### Without Nix

```sh
cargo build --release
```

The resulting binary is:

```sh
./target/release/fff
```

If you want to use it from your shell globally, put it on `PATH`:

```sh
ln -sf "$PWD/target/release/fff" "$HOME/bin/fff"
```

## Usage

### Grep mode

Bare `fff` behaves like a basic `ag`/`rg` replacement.

```sh
fff "needle" .
fff -F "literal text" src
fff -C 2 "HistoryDirection" src/lib.rs
fff --fuzzy "cfilt" .
```

Supported flags today:

- `-F`, `--fixed-strings`
- `--fuzzy`
- `-C`, `-B`, `-A`
- `-m`, `--max-matches-per-file`
- `--page-limit`
- `--smart-case`

Notes:

- regex is the default mode
- output is grouped by file in a style closer to `ag`
- when stdout is a terminal, matches are highlighted
- this is still a basic replacement, not full `ag`/`rg` flag parity

### File picker

```sh
fff files
fff files --base-path ~/projects/melange
```

The picker starts a fresh scan on every launch. While it runs, a saved index
can show provisional matches marked `cached, refreshing…`. Results update
automatically when the scan completes and as the file watcher reports changes.
If you press Enter on a cached match, the picker waits for the same path to
appear in the fresh results. If the path disappears, the picker stays open.

Snapshots contain file paths and metadata and live in the system cache
directory under `fff-shell-widget`. Deleting a snapshot just makes the
next launch start with an empty list. Confirmed selections update file
ranking and associate nonempty file queries with the selected path.
Grep reads the current files directly and skips the directory scan when you
specify a file.

### History picker

```sh
fff history
FFF_HISTORY_QUERY="nix" fff history
FFF_HISTORY_DIRECTION=forward fff history
```

History mode will:

- read commands from stdin if provided
- otherwise fall back to `HISTFILE` or `~/.zsh_history`
- fuzzy-match the current query against commands
- dedupe identical commands while preserving recency direction

### Prompt shortcuts

Both `fff files` and `fff history` use these shortcuts while the picker is open.
Alt acts as Meta. On macOS, set Option to send Esc in your terminal if
these shortcuts type special characters.

| Keys | Action |
| --- | --- |
| `Ctrl+A` / `Ctrl+E` or Home / End | Move to the start / end of the prompt |
| `Ctrl+B` / `Ctrl+F` or ← / → | Move back / forward one character |
| `Alt+B` / `Alt+F` | Move back / forward one word |
| `Ctrl+H` / `Ctrl+D` or Backspace / Delete | Delete the previous / next character |
| `Ctrl+U` / `Ctrl+K` | Kill from the cursor to the start / end of the prompt |
| `Ctrl+W` or `Alt+Backspace` | Kill the previous word |
| `Alt+D` or `Alt+Delete` | Kill the next word |
| `Ctrl+Y` | Insert the most recent kill at the cursor |
| `Alt+Y` | Cycle through earlier kills immediately after `Ctrl+Y` or `Alt+Y` |
| `Ctrl+T` / `Alt+T` | Swap adjacent characters / words |
| `Alt+U` / `Alt+L` / `Alt+C` | Uppercase / lowercase / capitalize through the end of the word |
| `Ctrl+_` or `Ctrl+/` | Undo the last edit |
| `Ctrl+P` / `Ctrl+N` or ↑ / ↓ | Move up / down the results. `Ctrl+J` also moves down |
| Enter | Accept the selection |
| `Ctrl+G`, `Ctrl+C` or Esc | Cancel the picker |

You can also hold Ctrl or Alt with ← / → to move by word, or with
Backspace / Delete to kill a word. Words are separated by whitespace,
so `src/main.rs` counts as one word.

Consecutive kills combine in their original order. For example, press
`Ctrl+W` twice, then `Ctrl+Y` to put both words back. Each picker keeps
its own last 16 kills until it closes.

## Zsh setup

If `fff` is on your `PATH`, this is enough to wire it into `Ctrl-T`, `Ctrl-R`, and `Ctrl-S`.

Add this to your `.zshrc`:

```zsh
[[ -o interactive ]] && stty -ixon 2>/dev/null || true

fff-file-widget() {
  local selected prefix=""

  selected=$(fff files) || {
    zle redisplay
    return 0
  }

  [[ -n "$selected" ]] || {
    zle redisplay
    return 0
  }

  if [[ -n "$LBUFFER" && "$LBUFFER[-1]" != ' ' ]]; then
    prefix=" "
  fi

  LBUFFER+="$prefix${(q-)selected}"
  zle redisplay
}

fff-history-widget() {
  local direction="$1" selected query
  local -A seen
  local key command

  setopt localoptions noposixbuiltins no_aliases noksharrays 2>/dev/null
  zmodload -F zsh/parameter p:history 2>/dev/null || {
    zle -M "fff history: failed to load zsh history parameter"
    return 1
  }

  query="$LBUFFER"
  selected="$(
    {
      if [[ "$direction" == "forward" ]]; then
        for key in ${(onk)history}; do
          command=${history[$key]}
          [[ -n ${seen[$command]-} ]] && continue
          seen[$command]=1
          print -rn -- "$command"$'\0'
        done
      else
        for key in ${(Onk)history}; do
          command=${history[$key]}
          [[ -n ${seen[$command]-} ]] && continue
          seen[$command]=1
          print -rn -- "$command"$'\0'
        done
      fi
    } | FFF_HISTORY_HEIGHT=12 FFF_HISTORY_QUERY="$query" fff history
  )" || {
    zle redisplay
    return 0
  }

  [[ -n "$selected" ]] || {
    zle redisplay
    return 0
  }

  BUFFER="$selected"
  CURSOR=${#BUFFER}
  zle reset-prompt
}

fff-history-backward-widget() {
  fff-history-widget backward
}

fff-history-forward-widget() {
  fff-history-widget forward
}

zle -N fff-file-widget
zle -N fff-history-backward-widget
zle -N fff-history-forward-widget

bindkey '^T' fff-file-widget
bindkey '^R' fff-history-backward-widget
bindkey '^S' fff-history-forward-widget
bindkey -M emacs '^T' fff-file-widget
bindkey -M emacs '^R' fff-history-backward-widget
bindkey -M emacs '^S' fff-history-forward-widget
bindkey -M vicmd '^R' fff-history-backward-widget
bindkey -M vicmd '^S' fff-history-forward-widget
bindkey -M viins '^T' fff-file-widget
bindkey -M viins '^R' fff-history-backward-widget
bindkey -M viins '^S' fff-history-forward-widget
```

## Development

Useful commands:

```sh
make build
make test
make fmt-check
make check
nix flake check
```

Release:

```sh
make release V=0.1.0
```

That script:

- updates the crate version
- commits the release
- tags it as `vX.Y.Z`
- pushes the branch and tag

GitHub Actions then builds release artifacts for the configured platforms.

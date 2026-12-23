# Working on Graph Dracula

[README.md](README.md) covers features, controls, the config format and how drawing works.

## Build and test

```sh
cargo test                                                  # includes the samples and the README config
cargo fmt                                                   # CI checks the formatting
cargo clippy --all-targets --features script                # must be free of warnings
cargo build --release                                       # about 90 s; use the dev build for UI checks
cargo check --target x86_64-pc-windows-gnu --target-dir target/win
```

A Windows binary links with `cargo zigbuild --release --target x86_64-pc-windows-gnu`.

CI checks the formatting and runs the tests and clippy on stable Rust, on Linux, Windows and macOS.

## Worktrees and landing

Branches land locally instead of through pull requests. Commit verified, task-related changes as you go and land
them; no separate approval is needed.

- Make each change in its own worktree, from the newest `main`:
  `git pull && git worktree add ../graph-dracula-<branch> -b <branch>` in the main checkout.
- Don't use `git stash`: every worktree shares one stash. Set work aside with a WIP commit.
- To land, rebase the branch onto the newest `main` and run the tests, formatting check, clippy and Windows check
  above. Never merge around a failure; compare with `main` first when it looks unrelated.
- Then merge, push and clean up in the main checkout:

  ```sh
  git merge --no-ff <branch> && git push origin main
  git worktree remove ../graph-dracula-<branch> && git branch -d <branch>
  ```

- CI repeats the checks after the push. Wait for it (`gh run list`, then `gh run watch <id> --exit-status`) and fix
  what fails.

## Release

Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, commit, then push the tag:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

[The release workflow](.github/workflows/release.yml) tests, builds and publishes. For a dry run that only
builds the archives: `gh workflow run release.yml`.

## Screenshots

The `script` feature replays input and saves screenshots. Its commands are listed at the top of
[`src/script.rs`](src/script.rs). Positions are in points in a 1280 × 820 window; on a Retina display the
picture has twice that size. `GRAPH_DRACULA_DIR` keeps your own settings and configs out of the run.

```sh
mkdir -p target/shots/settings
cat > target/shots/ride.txt <<'END'
move 700 200
shot target/shots/ride.bmp
quit
END
GRAPH_DRACULA_SCRIPT=target/shots/ride.txt GRAPH_DRACULA_DIR=target/shots/settings \
  cargo run --features script -- samples/e-bike/ride_2025-06-14.csv
sips -s format png target/shots/ride.bmp --out target/shots/ride.png   # macOS
```

- Set the theme with `theme = "mocha"` (or `latte`, `frappe`, `macchiato`) in
  `target/shots/settings/settings.toml`.
- Menus and dialogs fade in: add about 14 `move` lines before the `shot`.
- Don't click **Open** or **Open config folder** in a script; they open system windows.

## Speed

```sh
cargo run --example generate -- 3000000 target/big.csv
printf 'move 700 200\nbench 400\nquit\n' > target/shots/bench.txt
GRAPH_DRACULA_SCRIPT=target/shots/bench.txt GRAPH_DRACULA_DIR=target/shots/settings \
  cargo run --release --features script -- target/big.csv
```

It prints the CPU time per frame while zooming: a median of about 2 ms on an Apple silicon Mac. Hover over
the row count in the top bar to see the load time, about 0.15 s.

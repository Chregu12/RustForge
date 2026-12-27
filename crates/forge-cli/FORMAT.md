# Format Rust code with Forge

`forge pint` runs the Rust toolchain's `rustfmt` on Rust source files.
`forge fmt` is an alias. Install the Rustfmt component for the project's
toolchain and make it available on `PATH`. Use `RUSTFMT` to choose another
Rustfmt executable.

```sh
forge pint                       # format Rust files below this directory
forge fmt src tests              # format only these paths
forge pint --test src/lib.rs      # check one file without writing
forge pint --dry-run              # alias for --test
forge pint --repair               # apply changes and report them via exit status
forge pint --dirty                # apply to uncommitted Git changes
forge pint --test --diff=origin/main
forge pint --preset compact --exclude 'tests/fixtures/**'
```

Run from the directory you want to format. File arguments and exclusion paths
are relative to that directory. Absolute file arguments must remain inside
it. The command skips symbolic links, Windows junctions, and directories
named `.git`, `target`, `vendor` or `node_modules`.

Forge feeds each selected file to Rustfmt over standard input, so Rustfmt does
not follow module declarations into other files. Forge formats all selected
inputs before applying changes. It prepares replacements in the corresponding
directories, preserves file permissions, and checks that the original source
still matches the input before replacing each file. Each replacement is atomic.
With `--test`, source files stay untouched. Add `-v` to include clean files in
the report.

## Exit status

| Status | Meaning |
| --- | --- |
| 0 | Formatting succeeded, or a check or repair found no differences. |
| 1 | `--test` found differences or `--repair` corrected them. |
| 2 | An argument, Git, configuration, filesystem or Rustfmt error prevented the run. |

`--check` and `--ci` are aliases for `--test`. In CI, commit formatting changes
before rerunning a check. Use `forge pint --test` for the full directory or
`forge pint --test --diff=origin/main` for a pull request. Fetch the target
revision and enough history to compute the merge base before running a
diff-based check.

## Git selection

`--dirty` includes staged files, unstaged tracked changes, and untracked files
that Git does not ignore. It works in repositories with an unborn branch.
`--diff=REF` compares the tracked working tree, including staged changes,
against the merge base of `HEAD` and `REF`. Deleted files and untracked files
are omitted by this filter. Both options intersect their results with any
explicit paths and exclusions. Forge leaves the Git index untouched. Ordinary
recursive scans do not require Git and apply Forge's exclusions.

## Project settings

Place `forge-pint.json` in the directory from which you run the command, or
choose a file with `--config path/to/format.json`.

```json
{
  "preset": "standard",
  "exclude": ["tests/fixtures/**", "generated"],
  "notName": ["*.generated.rs"],
  "notPath": ["src/third_party.rs"],
  "rustfmtConfig": "rustfmt.toml",
  "rules": {
    "tab_spaces": 2,
    "use_small_heuristics": "Default"
  }
}
```

- `standard` uses Rustfmt's default width. `compact` selects 80 columns and
  `wide` selects 120 columns. `--preset` overrides the preset selected in JSON.
- `exclude` and repeatable `--exclude` match paths or glob patterns. Use
  forward slashes for portability. Patterns without a slash also match
  names in subdirectories. `notName` matches basenames, and `notPath` matches
  exact project-relative paths.
- `rustfmtConfig` is resolved relative to the JSON file. `--rustfmt-config`
  explicitly selects a Rustfmt configuration from the invocation directory.
  Otherwise, Rustfmt settings are discovered from each source directory.
  Forge applies the selected preset defaults and then explicit JSON `rules`
  over the Rustfmt file. Availability of options follows the installed Rustfmt.
- Forge uses the nearest Cargo package's Rust edition, including inherited
  workspace editions. Use `--edition 2024` to override it for a particular
  run. Standalone sources without a manifest default to Rust 2021.

The workflow follows the check, repair, changed-file, preset and exclusion
controls documented for [Laravel 13 Pint](https://laravel.com/docs/13.x/pint).
Rustfmt supplies the rules for Rust source.

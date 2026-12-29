use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::TempDir;

const UNSORTED: &str = "fn example(){let x=1;println!(\"{x}\");}\n";
const FORMATTED: &str = "fn example() {\n    let x = 1;\n    println!(\"{x}\");\n}\n";

struct Project(TempDir);

impl Project {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, relative: &str, content: &str) {
        let target = self.path().join(relative);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path().join(relative)).unwrap()
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.path().join("git-test-global"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_COUNT");
        command
    }

    fn forge(&self, arguments: &[&str]) -> Output {
        let executable = std::env::var_os("RF_FORGE_TEST_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_forge")));
        self.command(executable).args(arguments).output().unwrap()
    }

    fn git(&self, arguments: &[&str]) -> Output {
        let application = self
            .command("git")
            .args([
                "-c",
                "user.name=Forge Format Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=.git/no-test-hooks",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert_success(&application);
        application
    }
}

fn assert_code(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_success(output: &Output) {
    assert_code(output, 0);
}

#[test]
fn real_rustfmt_checks_repairs_and_keeps_unselected_modules_unchanged() {
    let project = Project::new();
    project.write("src/lib.rs", &format!("mod child;\n{UNSORTED}"));
    project.write("src/child.rs", UNSORTED);
    project.write("notes.txt", UNSORTED);
    project.write("target/debug/generated.rs", UNSORTED);
    project.write("vendor/copied.rs", UNSORTED);

    assert_code(&project.forge(&["fmt", "--dry-run", "src/lib.rs"]), 1);
    assert_eq!(
        project.read("src/lib.rs"),
        format!("mod child;\n{UNSORTED}")
    );
    assert_code(&project.forge(&["pint", "--repair", "src/lib.rs"]), 1);
    assert_eq!(
        project.read("src/lib.rs"),
        format!("mod child;\n{FORMATTED}")
    );
    assert_eq!(project.read("src/child.rs"), UNSORTED);
    assert_success(&project.forge(&["pint", "--ci", "src/lib.rs"]));
    assert_success(&project.forge(&["pint", "."]));
    assert_eq!(project.read("src/child.rs"), FORMATTED);
    assert_eq!(project.read("notes.txt"), UNSORTED);
    assert_eq!(project.read("target/debug/generated.rs"), UNSORTED);
    assert_eq!(project.read("vendor/copied.rs"), UNSORTED);
}

#[test]
fn configuration_applies_rustfmt_rules_presets_and_excludes() {
    let project = Project::new();
    project.write("src/include.rs", UNSORTED);
    project.write("src/exact.rs", UNSORTED);
    project.write("src/api.generated.rs", UNSORTED);
    project.write("src/archive/old.rs", UNSORTED);
    project.write("src/nested/file.rs", UNSORTED);
    project.write("src/manifest.rs", UNSORTED);
    project.write("settings/style.toml", "tab_spaces = 3\n");
    project.write(
        "settings/format.json",
        r#"{
            "preset": "wide",
            "exclude": ["**/archive"],
            "notName": ["*.generated.rs"],
            "notPath": ["src/exact.rs"],
            "rustfmtConfig": "style.toml",
            "rules": { "tab_spaces": 2, "newline_style": "Unix" }
        }"#,
    );
    let output = project.forge(&[
        "pint",
        "--config",
        "settings/format.json",
        "--preset",
        "compact",
        "--exclude",
        "src/nested/**",
        "--exclude",
        "manifest.rs",
        "src",
    ]);
    assert_success(&output);
    assert!(project.read("src/include.rs").contains("\n  let x = 1;"));
    for file in [
        "src/exact.rs",
        "src/api.generated.rs",
        "src/archive/old.rs",
        "src/nested/file.rs",
        "src/manifest.rs",
    ] {
        assert_eq!(project.read(file), UNSORTED, "{file}");
    }

    project.write("forge-pint.json", r#"{"rules":{"hard_tabs":true}}"#);
    assert_success(&project.forge(&["pint", "src/include.rs"]));
    assert!(project.read("src/include.rs").contains("\n\tlet x = 1;"));
}

#[test]
fn compact_preset_wraps_a_line_that_the_wide_preset_keeps() {
    let project = Project::new();
    let long = "fn example() { let value = function(abcdefghij, klmnopqrst, uvwxyzabcd, efghijklmn, opqrstuvwx, yzabcdefgh); }\n";
    project.write("compact.rs", long);
    project.write("wide.rs", long);
    assert_success(&project.forge(&["pint", "--preset", "compact", "compact.rs"]));
    let wide = project.path().canonicalize().unwrap().join("wide.rs");
    assert_success(&project.forge(&["pint", "--preset", "wide", wide.to_str().unwrap()]));
    assert!(project.read("compact.rs").lines().count() > project.read("wide.rs").lines().count());
}

#[test]
fn workspace_edition_and_rustfmt_settings_are_respected() {
    let project = Project::new();
    project.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"member\"]\n[workspace.package]\nedition = \"2024\"\n",
    );
    project.write(
        "member/Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition.workspace = true\n",
    );
    project.write("rustfmt.toml", "tab_spaces = 2\n");
    project.write(
        "member/src/lib.rs",
        "async fn sample(){let x=1; println!(\"{x}\");}\n",
    );

    assert_code(&project.forge(&["pint", "--edition", "2015", "member"]), 2);
    assert!(project
        .read("member/src/lib.rs")
        .starts_with("async fn sample(){"));
    assert_success(&project.forge(&["pint", "member"]));
    assert!(project.read("member/src/lib.rs").contains("\n  let x = 1;"));
}

#[test]
fn dirty_selection_preserves_git_index_and_handles_unborn_branches() {
    let project = Project::new();
    project.git(&["init", "-q", "-b", "main"]);
    project.write(".gitignore", "ignored.rs\n");
    for path in ["staged.rs", "unstaged.rs", "unchanged.rs", "deleted.rs"] {
        project.write(path, FORMATTED);
    }
    project.git(&["add", "."]);
    project.git(&["commit", "-qm", "baseline"]);

    project.write("staged.rs", UNSORTED);
    project.git(&["add", "staged.rs"]);
    project.write("unstaged.rs", UNSORTED);
    project.write("untracked café.rs", UNSORTED);
    project.write("ignored.rs", UNSORTED);
    fs::remove_file(project.path().join("deleted.rs")).unwrap();
    let index = project.git(&["show", ":staged.rs"]).stdout;
    let output = project.forge(&["pint", "--dirty"]);
    assert_success(&output);
    let list = String::from_utf8_lossy(&output.stdout);
    assert!(list.contains("untracked café.rs"), "{list}");
    for path in [
        "staged.rs",
        "unstaged.rs",
        "untracked café.rs",
        "unchanged.rs",
    ] {
        assert_eq!(project.read(path), FORMATTED, "{path}");
    }
    assert_eq!(project.read("ignored.rs"), UNSORTED);
    assert!(!project.path().join("deleted.rs").exists());
    assert_eq!(project.git(&["show", ":staged.rs"]).stdout, index);

    let unborn = Project::new();
    unborn.git(&["init", "-q", "-b", "main"]);
    unborn.write("first.rs", UNSORTED);
    unborn.git(&["add", "first.rs"]);
    assert_success(&unborn.forge(&["pint", "--dirty", "."]));
    assert_eq!(unborn.read("first.rs"), FORMATTED);
}

#[test]
fn diff_uses_merge_base_and_checks_only_selected_tracked_changes() {
    let project = Project::new();
    project.git(&["init", "-q", "-b", "main"]);
    project.write("baseline.rs", UNSORTED);
    project.write("src/pending.rs", FORMATTED);
    project.git(&["add", "."]);
    project.git(&["commit", "-qm", "baseline"]);
    project.git(&["checkout", "-qb", "feature"]);
    project.write("src/feature.rs", UNSORTED);
    project.write("outside.rs", UNSORTED);
    project.git(&["add", "."]);
    project.git(&["commit", "-qm", "feature"]);
    project.git(&["checkout", "-q", "main"]);
    project.write("main-only.rs", UNSORTED);
    project.git(&["add", "main-only.rs"]);
    project.git(&["commit", "-qm", "main"]);
    project.git(&["checkout", "-q", "feature"]);
    project.write("src/pending.rs", UNSORTED);
    project.write("src/untracked.rs", UNSORTED);

    assert_code(&project.forge(&["pint", "--test", "--diff=main", "src"]), 1);
    assert_eq!(project.read("src/feature.rs"), UNSORTED);
    assert_success(&project.forge(&["pint", "--diff=main", "src"]));
    assert_eq!(project.read("src/feature.rs"), FORMATTED);
    assert_eq!(project.read("src/pending.rs"), FORMATTED);
    for path in ["baseline.rs", "outside.rs", "src/untracked.rs"] {
        assert_eq!(project.read(path), UNSORTED, "{path}");
    }
    assert_code(&project.forge(&["pint", "--diff=no-such-ref"]), 2);
    assert_code(&project.forge(&["pint", "--dirty", "--diff=main"]), 2);
}

#[test]
fn parse_failure_or_external_file_leaves_sources_untouched() {
    let project = Project::new();
    let other = Project::new();
    project.write("a.rs", UNSORTED);
    project.write("z.rs", "fn unclosed(");
    other.write("other.rs", UNSORTED);

    assert_code(&project.forge(&["pint"]), 2);
    assert_eq!(project.read("a.rs"), UNSORTED);
    assert_eq!(project.read("z.rs"), "fn unclosed(");
    let outsider = other.path().join("other.rs");
    assert_code(&project.forge(&["pint", outsider.to_str().unwrap()]), 2);
    assert_eq!(other.read("other.rs"), UNSORTED);
    assert_code(&project.forge(&["pint", "--dirty"]), 2);

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outsider, project.path().join("linked.rs")).unwrap();
        assert_code(&project.forge(&["pint", "linked.rs"]), 2);
        assert_eq!(other.read("other.rs"), UNSORTED);

        fs::hard_link(
            other.path().join("other.rs"),
            project.path().join("hard.rs"),
        )
        .unwrap();
        assert_success(&project.forge(&["pint", "hard.rs"]));
        assert_eq!(project.read("hard.rs"), FORMATTED);
        assert_eq!(other.read("other.rs"), UNSORTED);
    }
}

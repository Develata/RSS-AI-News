use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

pub(crate) fn check_acceptance_documents(repo_root: &Path) -> Result<(), String> {
    let root = repo_root.join("docs/acceptance-cases");
    let index = read(&root.join("README.md"))?;
    let mut indexed = BTreeMap::new();
    let mut ids = HashSet::new();
    for row in index.lines().filter(|line| line.starts_with("| AC-")) {
        let cells: Vec<_> = row.trim_matches('|').split('|').map(str::trim).collect();
        let [id, link, status] = cells.as_slice() else {
            return Err(format!("malformed acceptance index row: {row}"));
        };
        if !ids.insert(*id) {
            return Err(format!("duplicate acceptance case ID: {id}"));
        }
        let relative = link
            .split_once("](./")
            .and_then(|(_, target)| target.strip_suffix(')'))
            .ok_or_else(|| format!("{id}: invalid relative link {link}"))?;
        if indexed
            .insert(root.join(relative), (*id, *status))
            .is_some()
        {
            return Err(format!("{id}: duplicate index link {relative}"));
        }
    }
    let mut files = Vec::new();
    collect_markdown_files(&root, &mut files)?;
    if indexed.is_empty() {
        return Err("empty acceptance index".into());
    }
    for path in files {
        let (id, expected) = indexed
            .remove(&path)
            .ok_or_else(|| format!("missing acceptance index row for {}", path.display()))?;
        let content = read(&path)?;
        if !content.starts_with(&format!("# {id}:")) {
            return Err(format!("{}: title must name {id}", path.display()));
        }
        let actual = content
            .lines()
            .skip_while(|line| *line != "## 当前状态")
            .skip(1)
            .map(str::trim)
            .find(|line| !line.is_empty())
            .and_then(|line| {
                line.strip_prefix('`')?
                    .split_once('`')
                    .map(|(word, _)| word)
            });
        if !matches!(
            actual,
            Some("passing" | "partial" | "regression" | "deprecated")
        ) || actual != Some(expected)
        {
            return Err(format!(
                "{id}: index status {expected:?}, case status {actual:?}"
            ));
        }
    }
    if let Some(path) = indexed.keys().next() {
        return Err(format!(
            "acceptance index points to missing case {}",
            path.display()
        ));
    }
    Ok(())
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
}

fn collect_markdown_files(root: &Path, output: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            collect_markdown_files(&path, output)?;
        } else if path.extension().is_some_and(|ext| ext == "md")
            && path.file_name().is_some_and(|name| name != "README.md")
        {
            output.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::resources::SmokeWorkspace;

    #[test]
    fn status_comes_from_the_case_heading_and_must_match_the_index() {
        let dir = SmokeWorkspace::new("case-index", false);
        let root = dir.path().join("docs/acceptance-cases");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("README.md"),
            "| AC-C-01 | [A](./a.md) | passing |",
        )
        .unwrap();
        let case = root.join("a.md");
        fs::write(
            &case,
            "# AC-C-01: A\n旧状态 `passing`\n## 当前状态\n\n`partial`",
        )
        .unwrap();
        assert!(
            check_acceptance_documents(dir.path())
                .unwrap_err()
                .contains("partial")
        );
        fs::write(case, "# AC-C-01: A\n## 当前状态\n\n`passing`").unwrap();
        check_acceptance_documents(dir.path()).unwrap();
    }
}

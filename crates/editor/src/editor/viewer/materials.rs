//! The material assets a viewer's parts name (`ViewerPart::material`).
//!
//! A part names its material by the asset's source path, relative to the
//! project (`assets/materials/brick_red.material.ron`). `ViewerState`
//! resolves every distinct path once per build, and again whenever an
//! asset changed (`material::asset::generation`). This needs no GPU: it
//! finds the asset in the database and reads its file, so a path that is
//! no material asset, or a file that cannot be read, is reported as a
//! Warning problem (code "material") with the output's other problems, and
//! its parts are drawn in their colour. The view (`view::paint`) puts the
//! resolved materials on its model with `material::asset::material_for_asset`,
//! the loader every model's material slots use.

use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

use ferrite::core::{
    assets::{self, AssetDatabase, AssetId, AssetKind},
    material::asset::MaterialFile,
    viewer::{ProblemLevel, ViewerOutput, ViewerPart, ViewerProblem},
};

/// The code of the problem a part's material that cannot be used comes with.
pub const MATERIAL_CODE: &str = "material";

/// The material asset a path stands for, or why it is not used (English,
/// for the problem's text).
pub type Resolution = Result<AssetId, String>;

/// Per distinct path the output's parts name: its resolution.
pub type Resolved = BTreeMap<String, Resolution>;

/// `path` in the project's asset database (`assets::database`), as
/// `resolve_in` says.
pub fn resolve(path: &str) -> Resolution {
    // The guard is let go before the file is read.
    let (id, source) = find_material(&assets::database(), path)?;
    readable(id, &source)
}

/// `path` in `database`: the material asset whose source file it is,
/// if that file can be read as a material.
#[cfg_attr(not(test), allow(dead_code))]
pub fn resolve_in(database: &AssetDatabase, path: &str) -> Resolution {
    let (id, source) = find_material(database, path)?;
    readable(id, &source)
}

/// The material asset whose source is `path` (project relative), and its
/// source file. The database's root is the project's assets folder, so the
/// project is its parent. Paths are compared as written, `\` read as `/`
/// and `.` steps left out: no file system calls, as this runs per build.
fn find_material(database: &AssetDatabase, path: &str) -> Result<(AssetId, PathBuf), String> {
    let project = database.root().parent().unwrap_or(Path::new(""));
    let wanted = normalised(&project.join(path.trim().replace('\\', "/")));
    let entry = database
        .iter()
        .find(|e| normalised(&e.source_path()) == wanted)
        .ok_or_else(|| "no asset of the project has this file".to_string())?;
    if !matches!(entry.meta.kind, AssetKind::Material(_)) {
        return Err(format!("the asset '{}' is a {}, not a material", entry.meta.name, entry.meta.kind.label().to_lowercase()));
    }
    Ok((entry.meta.id, entry.source_path()))
}

/// `id` when its file `source` reads as a material.
fn readable(id: AssetId, source: &Path) -> Resolution {
    MaterialFile::load(source).map(|_| id).map_err(|e| format!("it cannot be read: {e}"))
}

/// `path` without its `.` steps.
fn normalised(path: &Path) -> PathBuf {
    path.components().filter(|c| !matches!(c, Component::CurDir)).collect()
}

/// Every distinct path `output`'s parts name, resolved by `resolve`.
pub fn resolve_all(output: &ViewerOutput, resolve: impl Fn(&str) -> Resolution) -> Resolved {
    let mut resolved = Resolved::new();
    for path in output.parts.iter().filter_map(|p| p.material.as_deref()) {
        if !resolved.contains_key(path) {
            resolved.insert(path.to_string(), resolve(path));
        }
    }
    resolved
}

/// The material asset `part` is drawn with: `None` without a material,
/// or when its path did not resolve (it is drawn in its colour then).
pub fn asset_of(part: &ViewerPart, resolved: &Resolved) -> Option<AssetId> {
    resolved.get(part.material.as_deref()?)?.as_ref().ok().copied()
}

/// How many of `output`'s parts name each path.
pub fn counts(output: &ViewerOutput) -> BTreeMap<&str, usize> {
    let mut counts = BTreeMap::new();
    for path in output.parts.iter().filter_map(|p| p.material.as_deref()) {
        *counts.entry(path).or_default() += 1;
    }
    counts
}

/// One Warning per path that did not resolve, naming the path, how many
/// parts it leaves in their colour and why.
pub fn problems(output: &ViewerOutput, resolved: &Resolved) -> Vec<ViewerProblem> {
    let counts = counts(output);
    resolved
        .iter()
        .filter_map(|(path, resolution)| {
            let why = resolution.as_ref().err()?;
            let parts = counts.get(path.as_str()).copied().unwrap_or(0);
            let parts = if parts == 1 { "1 part".to_string() } else { format!("{parts} parts") };
            Some(ViewerProblem {
                level: ProblemLevel::Warning,
                code: MATERIAL_CODE.into(),
                text: format!("Material '{path}' not used, {parts} drawn in their colour: {why}"),
                page: None,
                point: None,
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use ferrite::core::model::generated::MeshPart;

    use super::*;

    /// A folder in the system's temp folder, removed when dropped.
    struct TempProject(PathBuf);

    impl TempProject {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ferrite-viewer-materials-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("assets/materials")).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn part(name: &str, material: Option<&str>) -> ViewerPart {
        ViewerPart {
            name: name.into(),
            layer: "Body".into(),
            mesh: MeshPart::default(),
            colour: [200, 100, 50],
            opacity: 255,
            material: material.map(String::from),
        }
    }

    #[test]
    fn a_path_resolves_to_its_material_asset_and_nothing_else_does() {
        let project = TempProject::new("resolve");
        let assets = project.0.join("assets");
        let brick = assets.join("materials/brick_red.material.ron");
        MaterialFile::default().save(&brick).unwrap();
        let broken = assets.join("materials/broken.material.ron");
        MaterialFile::default().save(&broken).unwrap();
        let graph = assets.join("materials/walls.matgraph.ron");
        ferrite::core::material::standard_graph().graph.save(&graph).unwrap();
        let mut database = AssetDatabase::new(&assets);
        let id = database.import(&brick).unwrap();
        database.import(&broken).unwrap();
        database.import(&graph).unwrap();
        std::fs::write(&broken, "not ron (").unwrap();

        assert_eq!(resolve_in(&database, "assets/materials/brick_red.material.ron"), Ok(id));
        // Spelled with `.` steps or backslashes, it is the same file.
        assert_eq!(resolve_in(&database, "./assets/materials/./brick_red.material.ron"), Ok(id));
        assert_eq!(resolve_in(&database, "assets\\materials\\brick_red.material.ron"), Ok(id));
        let missing = resolve_in(&database, "assets/materials/missing.material.ron").unwrap_err();
        assert!(missing.contains("no asset"), "{missing}");
        // Relative to the assets folder is not the project's path.
        assert!(resolve_in(&database, "materials/brick_red.material.ron").is_err());
        let not_material = resolve_in(&database, "assets/materials/walls.matgraph.ron").unwrap_err();
        assert!(not_material.contains("material graph, not a material"), "{not_material}");
        let unreadable = resolve_in(&database, "assets/materials/broken.material.ron").unwrap_err();
        assert!(unreadable.contains("cannot be read"), "{unreadable}");
    }

    #[test]
    fn each_path_is_resolved_once_and_bad_ones_are_warnings() {
        let id = AssetId::new();
        let output = ViewerOutput {
            parts: vec![
                part("wall_1", Some("assets/materials/brick.material.ron")),
                part("wall_2", Some("assets/materials/brick.material.ron")),
                part("roof", Some("assets/materials/missing.material.ron")),
                part("floor", None),
            ],
            ..Default::default()
        };
        let asked = std::cell::Cell::new(0);
        let resolved = resolve_all(&output, |path| {
            asked.set(asked.get() + 1);
            if path.contains("brick") { Ok(id) } else { Err("no asset of the project has this file".into()) }
        });
        assert_eq!(asked.get(), 2);
        assert_eq!(resolved.len(), 2);
        assert_eq!(asset_of(&output.parts[0], &resolved), Some(id));
        assert_eq!(asset_of(&output.parts[2], &resolved), None);
        assert_eq!(asset_of(&output.parts[3], &resolved), None);
        assert_eq!(counts(&output).into_iter().collect::<Vec<_>>(), vec![
            ("assets/materials/brick.material.ron", 2),
            ("assets/materials/missing.material.ron", 1)
        ]);

        let problems = problems(&output, &resolved);
        assert_eq!(problems.len(), 1);
        let p = &problems[0];
        assert_eq!((p.level, p.code.as_str()), (ProblemLevel::Warning, MATERIAL_CODE));
        assert_eq!(
            p.text,
            "Material 'assets/materials/missing.material.ron' not used, 1 part drawn in their colour: no asset of the project has this file"
        );
    }
}

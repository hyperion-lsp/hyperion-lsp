// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Maven POM parser for extracting dependencies and project information.

use super::model::{
    DependencyScope, MavenDependency, MavenProfile, MavenProject, ParentPom, ProfileActivation,
};
use crate::io::{read_utf8_file_bounded, MAX_BUILD_FILE_BYTES};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::path::{Path, PathBuf};
use tracing::{debug, info};

/// Errors that can occur during Maven parsing
#[derive(Debug, thiserror::Error)]
pub enum MavenParserError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("XML parse error: {0}")]
    XmlError(String),

    #[error("POM file not found: {0}")]
    PomNotFound(PathBuf),

    #[error("Parse error: {0}")]
    ParseError(String),
}

pub type Result<T> = std::result::Result<T, MavenParserError>;

/// Maven POM parser
pub struct MavenParser;

impl MavenParser {
    /// Parse a Maven project from a directory
    pub async fn parse_project(project_dir: &Path) -> Result<MavenProject> {
        info!("Parsing Maven project at: {:?}", project_dir);

        let pom_path = project_dir.join("pom.xml");
        if !pom_path.exists() {
            return Err(MavenParserError::PomNotFound(pom_path));
        }

        let artifact_id = project_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();

        let mut project = MavenProject::new(artifact_id, project_dir.to_path_buf());

        Self::parse_pom(&pom_path, &mut project)?;

        info!(
            "Parsed Maven project '{}' with {} dependencies",
            project.artifact_id,
            project.dependencies.len()
        );

        Ok(project)
    }

    /// Parse pom.xml file.
    ///
    /// Elements are matched by their full path below `<project>`, so a
    /// `<dependency>` of a build plugin or a `<properties>` block inside a
    /// plugin configuration never reaches the project model. Values keep their
    /// `${...}` references: they are resolved once parents, profiles and
    /// imported BOMs have contributed their properties.
    pub fn parse_pom(path: &Path, project: &mut MavenProject) -> Result<()> {
        let content = read_utf8_file_bounded(path, MAX_BUILD_FILE_BYTES)?;
        let mut reader = Reader::from_str(&content);
        let mut buf = Vec::new();
        let mut stack: Vec<String> = Vec::new();
        let mut text = String::new();
        let mut builder = PomBuilder::default();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    stack.push(String::from_utf8_lossy(e.local_name().as_ref()).into_owned());
                    text.clear();
                    builder.open(&stack, project);
                }
                Ok(Event::Empty(e)) => {
                    // `<relativePath/>` and `<suffix/>` are elements with an
                    // empty value, exactly like `<suffix></suffix>`.
                    stack.push(String::from_utf8_lossy(e.local_name().as_ref()).into_owned());
                    builder.open(&stack, project);
                    builder.close(&stack, "", project);
                    stack.pop();
                    text.clear();
                }
                Ok(Event::Text(e)) => match e.unescape() {
                    Ok(value) => text.push_str(&value),
                    Err(error) => {
                        // Keep the raw text: a malformed entity must not erase the value.
                        tracing::warn!("POM text has an invalid entity: {error}");
                        text.push_str(&String::from_utf8_lossy(&e));
                    }
                },
                Ok(Event::CData(e)) => text.push_str(&String::from_utf8_lossy(&e)),
                Ok(Event::End(_)) => {
                    builder.close(&stack, text.trim(), project);
                    stack.pop();
                    text.clear();
                }
                Ok(Event::Eof) => break,
                Err(e) => {
                    return Err(MavenParserError::XmlError(format!(
                        "Error at position {}: {:?}",
                        reader.buffer_position(),
                        e
                    )));
                }
                _ => {}
            }

            buf.clear();
        }

        project.profiles = builder.profiles;
        Ok(())
    }
}

/// Where a `<dependency>` element sits in the POM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyList {
    Project,
    Managed,
    Profile,
    ProfileManaged,
}

impl DependencyList {
    /// The list a dependency at `path` (below `<project>`) belongs to. Other
    /// dependencies, such as those of build plugins, belong to no list.
    fn at(path: &str) -> Option<Self> {
        match path {
            "dependencies/dependency" => Some(Self::Project),
            "dependencyManagement/dependencies/dependency" => Some(Self::Managed),
            "profiles/profile/dependencies/dependency" => Some(Self::Profile),
            "profiles/profile/dependencyManagement/dependencies/dependency" => {
                Some(Self::ProfileManaged)
            }
            _ => None,
        }
    }
}

/// The state of one `parse_pom` run: the elements opened but not yet closed.
#[derive(Default)]
struct PomBuilder {
    dependency: Option<(DependencyList, MavenDependency)>,
    exclusion: (String, String),
    parent: ParentPom,
    profile: Option<MavenProfile>,
    profiles: Vec<MavenProfile>,
    activation_conditions: Vec<ProfileActivation>,
    activation_supported: bool,
    property_condition: (String, Option<String>),
    os_condition: (Option<String>, Option<String>, Option<String>),
    file_condition: (Option<String>, Option<String>),
}

/// The element path below `<project>`, such as `dependencies/dependency`, or
/// `None` outside of it.
fn project_path(stack: &[String]) -> Option<String> {
    match stack {
        [root, rest @ ..] if root == "project" => Some(rest.join("/")),
        _ => None,
    }
}

fn mark_unmodeled(project: &mut MavenProject, description: String) {
    if !project.unmodeled_features.contains(&description) {
        project.unmodeled_features.push(description);
    }
}

impl PomBuilder {
    fn open(&mut self, stack: &[String], project: &mut MavenProject) {
        let Some(path) = project_path(stack) else {
            return;
        };
        let name = stack.last().map(String::as_str).unwrap_or_default();
        let parent = stack
            .len()
            .checked_sub(2)
            .and_then(|index| stack.get(index))
            .map(String::as_str);
        let in_build = stack[..stack.len() - 1]
            .iter()
            .any(|component| component == "build");
        let unmodeled_build_feature = match name {
            "plugins" if parent == Some("build") => Some("build plugins"),
            "pluginManagement" if parent == Some("build") => Some("build pluginManagement"),
            "extensions" if parent == Some("build") => Some("build extensions"),
            "sourceDirectory"
            | "testSourceDirectory"
            | "resources"
            | "testResources"
            | "directory"
                if in_build =>
            {
                Some("custom build source/output paths")
            }
            "annotationProcessorPaths" => Some("compiler annotationProcessorPaths"),
            _ => None,
        };
        if let Some(feature) = unmodeled_build_feature {
            mark_unmodeled(project, format!("{feature} are not modeled"));
        }

        if let Some(field) = path.strip_prefix("profiles/profile/activation/") {
            if !supported_activation_field(parent, name) {
                self.activation_supported = false;
                mark_unmodeled(
                    project,
                    format!("profile activation field {field} is not modeled"),
                );
            }
        }

        if let Some(list) = DependencyList::at(&path) {
            self.dependency = Some((list, MavenDependency::default()));
            return;
        }
        match path.as_str() {
            "parent" => self.parent = ParentPom::default(),
            "profiles/profile" => {
                mark_unmodeled(
                    project,
                    "explicit Maven profile selection is not modeled".to_string(),
                );
                self.profile = Some(MavenProfile {
                    id: String::new(),
                    activation: ProfileActivation::Never,
                    active_by_default: false,
                    dependencies: Vec::new(),
                    properties: std::collections::HashMap::new(),
                });
                self.activation_conditions.clear();
                self.activation_supported = true;
            }
            "profiles/profile/dependencyManagement" => mark_unmodeled(
                project,
                "profile-scoped dependencyManagement is not modeled".to_string(),
            ),
            "profiles/profile/activation/property" => {
                self.property_condition = (String::new(), None);
            }
            "profiles/profile/activation/os" => self.os_condition = (None, None, None),
            "profiles/profile/activation/file" => self.file_condition = (None, None),
            _ if self.dependency.is_some() && path.ends_with("/exclusions/exclusion") => {
                self.exclusion = (String::new(), String::new());
            }
            _ => {}
        }
    }

    fn close(&mut self, stack: &[String], value: &str, project: &mut MavenProject) {
        let Some(path) = project_path(stack) else {
            return;
        };
        if let Some((list, _)) = self.dependency {
            if DependencyList::at(&path).is_some() {
                self.finish_dependency(project);
                return;
            }
            let dependency_path = match list {
                DependencyList::Project => "dependencies/dependency/",
                DependencyList::Managed => "dependencyManagement/dependencies/dependency/",
                DependencyList::Profile => "profiles/profile/dependencies/dependency/",
                DependencyList::ProfileManaged => {
                    "profiles/profile/dependencyManagement/dependencies/dependency/"
                }
            };
            if let Some(field) = path.strip_prefix(dependency_path) {
                self.dependency_field(field, value);
            }
            return;
        }

        if let Some(name) = path.strip_prefix("properties/") {
            if !name.contains('/') {
                project
                    .properties
                    .insert(name.to_string(), value.to_string());
            }
            return;
        }
        if let Some(rest) = path.strip_prefix("profiles/profile") {
            self.profile_field(rest, value, project);
            return;
        }
        let value = value.to_string();
        match path.as_str() {
            "groupId" => project.group_id = Some(value),
            "artifactId" => project.artifact_id = value,
            "version" => project.version = Some(value),
            "packaging" => project.packaging = value,
            "modules/module" => {
                debug!("Found module: {}", value);
                project.modules.push(value);
            }
            "parent/groupId" => self.parent.group_id = value,
            "parent/artifactId" => self.parent.artifact_id = value,
            "parent/version" => self.parent.version = value,
            // An empty relativePath disables the conventional ../pom.xml
            // lookup, so it is kept as `Some("")`.
            "parent/relativePath" => self.parent.relative_path = Some(value),
            "parent" => {
                let parent = std::mem::take(&mut self.parent);
                if !parent.group_id.is_empty()
                    && !parent.artifact_id.is_empty()
                    && !parent.version.is_empty()
                {
                    debug!("Found parent POM: {:?}", parent);
                    project.parent = Some(parent);
                }
            }
            _ => {}
        }
    }

    fn dependency_field(&mut self, field: &str, value: &str) {
        let Some((_, dependency)) = self.dependency.as_mut() else {
            return;
        };
        let text = || (!value.is_empty()).then(|| value.to_string());
        match field {
            "groupId" => dependency.group_id = value.to_string(),
            "artifactId" => dependency.artifact_id = value.to_string(),
            "version" => dependency.version = text(),
            "scope" if !value.is_empty() => {
                dependency.scope_explicit = true;
                if value.contains("${") {
                    dependency.scope_expression = Some(value.to_string());
                } else {
                    dependency.scope = DependencyScope::from_scope_str(value);
                }
            }
            "classifier" => dependency.classifier = text(),
            "type" if !value.is_empty() => {
                dependency.packaging = value.to_string();
                dependency.packaging_explicit = true;
            }
            "systemPath" => dependency.system_path = text(),
            "optional" if !value.is_empty() => {
                dependency.optional_explicit = true;
                if value.contains("${") {
                    dependency.optional_expression = Some(value.to_string());
                } else {
                    dependency.optional = value.eq_ignore_ascii_case("true");
                }
            }
            "exclusions/exclusion/groupId" => self.exclusion.0 = value.to_string(),
            "exclusions/exclusion/artifactId" => self.exclusion.1 = value.to_string(),
            "exclusions/exclusion" => {
                let exclusion = std::mem::take(&mut self.exclusion);
                if !exclusion.0.is_empty() && !exclusion.1.is_empty() {
                    dependency.exclusions.push(exclusion);
                }
            }
            _ => {}
        }
    }

    fn finish_dependency(&mut self, project: &mut MavenProject) {
        let Some((list, dependency)) = self.dependency.take() else {
            return;
        };
        if dependency.group_id.is_empty() || dependency.artifact_id.is_empty() {
            return;
        }
        match list {
            DependencyList::Project => {
                debug!("Found dependency: {}", dependency.coordinates());
                project.dependencies.push(dependency);
            }
            DependencyList::Managed
                if dependency.packaging == "pom" && dependency.scope == DependencyScope::Import =>
            {
                debug!("Found BOM import: {}", dependency.coordinates());
                project.bom_imports.push(dependency);
            }
            DependencyList::Managed => project.insert_managed_dependency(dependency),
            DependencyList::Profile => {
                // Omitted attributes stay empty until the profile has merged
                // with the base declarations. Management fills them afterwards.
                if let Some(profile) = self.profile.as_mut() {
                    debug!("Found profile dependency: {}", dependency.coordinates());
                    profile.dependencies.push(dependency);
                }
            }
            // Not a real edge. The feature marker set when the section opened
            // keeps the model incomplete.
            DependencyList::ProfileManaged => {}
        }
    }

    /// A closed element below `<profile>`; `rest` is its path after
    /// `profiles/profile`, empty for the profile itself.
    fn profile_field(&mut self, rest: &str, value: &str, project: &mut MavenProject) {
        if rest.is_empty() {
            self.finish_profile();
            return;
        }
        if rest == "/modules/module" {
            mark_unmodeled(
                project,
                "profile-scoped reactor modules are not modeled".to_string(),
            );
            return;
        }
        let Some(profile) = self.profile.as_mut() else {
            return;
        };
        if rest == "/id" {
            profile.id = value.to_string();
            return;
        }
        if let Some(name) = rest.strip_prefix("/properties/") {
            if !name.contains('/') {
                profile
                    .properties
                    .insert(name.to_string(), value.to_string());
            }
            return;
        }
        let Some(field) = rest.strip_prefix("/activation/") else {
            return;
        };
        let text = || Some(value.to_string());
        match field {
            "activeByDefault" => {
                profile.active_by_default = value == "true";
                if !matches!(value, "true" | "false" | "") {
                    self.activation_supported = false;
                    mark_unmodeled(
                        project,
                        "profile activeByDefault flag is not a static boolean".to_string(),
                    );
                }
            }
            "jdk" => self.activation_conditions.push(if value.is_empty() {
                ProfileActivation::Never
            } else {
                ProfileActivation::ByJDK(value.to_string())
            }),
            "property/name" => self.property_condition.0 = value.to_string(),
            "property/value" => self.property_condition.1 = text(),
            "property" => {
                let (name, value) = std::mem::take(&mut self.property_condition);
                if name.is_empty() {
                    self.activation_supported = false;
                    mark_unmodeled(
                        project,
                        "profile property activation has no name".to_string(),
                    );
                } else {
                    self.activation_conditions
                        .push(ProfileActivation::ByProperty { name, value });
                }
            }
            "os/name" => self.os_condition.0 = text(),
            "os/arch" => self.os_condition.1 = text(),
            "os/version" => self.os_condition.2 = text(),
            "os" => {
                let (name, arch, version) = std::mem::take(&mut self.os_condition);
                self.activation_conditions.push(
                    if name.is_none() && arch.is_none() && version.is_none() {
                        ProfileActivation::Never
                    } else {
                        ProfileActivation::ByOS {
                            name,
                            arch,
                            version,
                        }
                    },
                );
            }
            "file/exists" => self.file_condition.0 = text(),
            "file/missing" => self.file_condition.1 = text(),
            "file" => {
                let (exists, missing) = std::mem::take(&mut self.file_condition);
                self.activation_conditions
                    .push(if exists.is_none() && missing.is_none() {
                        ProfileActivation::Never
                    } else {
                        ProfileActivation::ByFile {
                            exists: exists.map(PathBuf::from),
                            missing: missing.map(PathBuf::from),
                        }
                    });
            }
            _ => {}
        }
    }

    fn finish_profile(&mut self) {
        let Some(mut profile) = self.profile.take() else {
            return;
        };
        profile.activation = if self.activation_supported {
            match self.activation_conditions.len() {
                0 => ProfileActivation::Never,
                1 => self.activation_conditions.pop().unwrap(),
                _ => ProfileActivation::All(std::mem::take(&mut self.activation_conditions)),
            }
        } else {
            // Unsupported conditions cannot justify applying the profile,
            // including its default flag, to the effective classpath.
            profile.active_by_default = false;
            ProfileActivation::Never
        };
        if !profile.id.is_empty() {
            debug!("Found profile: {}", profile.id);
            self.profiles.push(profile);
        }
    }
}

fn supported_activation_field(parent: Option<&str>, field: &str) -> bool {
    matches!(
        (parent, field),
        (
            Some("activation"),
            "activeByDefault" | "jdk" | "os" | "property" | "file"
        ) | (Some("os"), "name" | "arch" | "version")
            | (Some("property"), "name" | "value")
            | (Some("file"), "exists" | "missing")
    )
}

#[cfg(test)]
mod completeness_tests {
    use super::*;

    #[test]
    fn top_level_coordinates_are_not_confused_with_nested_coordinates() {
        let temp = tempfile::tempdir().unwrap();
        let pom = temp.path().join("pom.xml");
        std::fs::write(
            &pom,
            r"<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>root</artifactId><version>1</version><dependencies><dependency><groupId>org.other</groupId><artifactId>child</artifactId><version>2</version></dependency></dependencies></project>",
        )
        .unwrap();
        let mut project = MavenProject::new("placeholder".to_string(), temp.path().to_path_buf());

        MavenParser::parse_pom(&pom, &mut project).unwrap();

        assert_eq!(project.group_id.as_deref(), Some("org.example"));
        assert_eq!(project.artifact_id, "root");
        assert_eq!(project.version.as_deref(), Some("1"));
        assert_eq!(project.dependencies.len(), 1);
        assert_eq!(project.dependencies[0].group_id, "org.other");
        assert_eq!(project.dependencies[0].artifact_id, "child");
        assert_eq!(project.dependencies[0].version.as_deref(), Some("2"));
    }

    #[test]
    fn unsupported_profile_model_features_are_explicit_and_not_fake_edges() {
        let temp = tempfile::tempdir().unwrap();
        let pom = temp.path().join("pom.xml");
        std::fs::write(
            &pom,
            r"<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>root</artifactId><version>1</version><profiles><profile><id>complex</id><activation><activeByDefault>true</activeByDefault></activation><modules><module>child</module></modules><dependencyManagement><dependencies><dependency><groupId>org.example</groupId><artifactId>managed</artifactId><version>2</version></dependency></dependencies></dependencyManagement></profile></profiles></project>",
        )
        .unwrap();
        let mut project = MavenProject::new("root".to_string(), temp.path().to_path_buf());

        MavenParser::parse_pom(&pom, &mut project).unwrap();

        assert!(project
            .unmodeled_features
            .iter()
            .any(|feature| feature.contains("profile-scoped dependencyManagement")));
        assert!(project
            .unmodeled_features
            .iter()
            .any(|feature| feature.contains("profile-scoped reactor modules")));
        assert!(project.profiles[0].active_by_default);
        assert!(project.dependencies.is_empty());
    }

    #[test]
    fn build_plugins_extensions_and_processor_paths_fail_completeness_closed() {
        for (construct, expected_feature) in [
            (
                "<build><plugins><plugin><groupId>org.example</groupId><artifactId>generator</artifactId></plugin></plugins></build>",
                "build plugins",
            ),
            (
                "<build><pluginManagement><plugins/></pluginManagement></build>",
                "pluginManagement",
            ),
            (
                "<build><extensions><extension><groupId>org.example</groupId><artifactId>extension</artifactId><version>1</version></extension></extensions></build>",
                "build extensions",
            ),
            (
                "<build><plugins><plugin><configuration><annotationProcessorPaths><path><groupId>org.example</groupId><artifactId>processor</artifactId><version>1</version></path></annotationProcessorPaths></configuration></plugin></plugins></build>",
                "annotationProcessorPaths",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let pom = temp.path().join("pom.xml");
            std::fs::write(
                &pom,
                format!(
                    "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>root</artifactId><version>1</version>{construct}</project>"
                ),
            )
            .unwrap();
            let mut project =
                MavenProject::new("root".to_string(), temp.path().to_path_buf());

            MavenParser::parse_pom(&pom, &mut project).unwrap();

            assert!(
                project
                    .unmodeled_features
                    .iter()
                    .any(|feature| feature.contains(expected_feature)),
                "{construct} must retain an explicit completeness blocker: {:?}",
                project.unmodeled_features
            );
            assert!(
                !super::super::resolver::MavenResolver::new()
                    .finalize_project_dependencies(&mut project),
                "{construct} must never produce a complete effective model"
            );
        }
    }

    #[test]
    fn dependency_management_uses_full_variant_key_and_inherits_attributes() {
        let temp = tempfile::tempdir().unwrap();
        let pom = temp.path().join("pom.xml");
        std::fs::write(
            &pom,
            r#"<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>root</artifactId><version>1</version>
<dependencyManagement><dependencies>
  <dependency><groupId>org.example</groupId><artifactId>library</artifactId><version>1</version><scope>runtime</scope><optional>true</optional><exclusions><exclusion><groupId>bad</groupId><artifactId>transitive</artifactId></exclusion></exclusions></dependency>
  <dependency><groupId>org.example</groupId><artifactId>library</artifactId><version>2</version><type>test-jar</type><classifier>tests</classifier></dependency>
</dependencies></dependencyManagement>
<dependencies>
  <dependency><groupId>org.example</groupId><artifactId>library</artifactId></dependency>
  <dependency><groupId>org.example</groupId><artifactId>library</artifactId><type>test-jar</type><classifier>tests</classifier></dependency>
</dependencies></project>"#,
        )
        .unwrap();
        let mut project = MavenProject::new("root".to_string(), temp.path().to_path_buf());

        MavenParser::parse_pom(&pom, &mut project).unwrap();
        super::super::resolver::MavenResolver::new().finalize_project_dependencies(&mut project);

        assert_eq!(
            project.dependencies[0].version.as_deref(),
            Some("1"),
            "managed dependencies: {:#?}; direct dependencies: {:#?}",
            project.managed_dependencies,
            project.dependencies,
        );
        assert_eq!(project.dependencies[0].scope, DependencyScope::Runtime);
        assert!(project.dependencies[0].optional);
        assert_eq!(
            project.dependencies[0].exclusions,
            vec![("bad".to_string(), "transitive".to_string())]
        );
        assert_eq!(project.dependencies[1].version.as_deref(), Some("2"));
    }

    #[test]
    fn system_path_is_retained_as_the_dependency_artifact_identity() {
        let temp = tempfile::tempdir().unwrap();
        let exact = temp.path().join("vendor/system.jar");
        let pom = temp.path().join("pom.xml");
        std::fs::write(
            &pom,
            r#"<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>root</artifactId><version>1</version><dependencies><dependency><groupId>org.example</groupId><artifactId>system-library</artifactId><version>1</version><scope>system</scope><systemPath>${project.basedir}/vendor/system.jar</systemPath></dependency></dependencies></project>"#,
        )
        .unwrap();
        let mut project = MavenProject::new("root".to_string(), temp.path().to_path_buf());

        MavenParser::parse_pom(&pom, &mut project).unwrap();
        super::super::resolver::MavenResolver::new().finalize_project_dependencies(&mut project);

        assert_eq!(project.dependencies.len(), 1);
        assert_eq!(project.dependencies[0].scope, DependencyScope::System);
        assert_eq!(
            project.dependencies[0].system_path.as_deref(),
            exact.to_str()
        );
    }

    #[test]
    fn plugin_configuration_never_reaches_the_project_model() {
        let temp = tempfile::tempdir().unwrap();
        let pom = temp.path().join("pom.xml");
        std::fs::write(
            &pom,
            r"<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId><artifactId>root</artifactId><version>1</version><packaging>jar</packaging>
<properties><kept>yes</kept></properties>
<build><plugins><plugin><groupId>org.example</groupId><artifactId>plugin</artifactId><version>1</version>
<configuration><packaging>war</packaging><properties><kept>no</kept></properties><modules><module>elsewhere</module></modules></configuration>
<dependencies><dependency><groupId>org.example</groupId><artifactId>plugin-only</artifactId><version>1</version></dependency></dependencies>
</plugin></plugins></build>
<profiles><profile><id>real</id><build><plugins><plugin><executions><execution><id>not-the-profile</id></execution></executions></plugin></plugins></build></profile></profiles>
</project>",
        )
        .unwrap();
        let mut project = MavenProject::new("root".to_string(), temp.path().to_path_buf());

        MavenParser::parse_pom(&pom, &mut project).unwrap();

        assert_eq!(project.packaging, "jar");
        assert_eq!(project.properties["kept"], "yes");
        assert!(project.modules.is_empty());
        assert!(project.dependencies.is_empty());
        assert_eq!(project.profiles[0].id, "real");
    }
}

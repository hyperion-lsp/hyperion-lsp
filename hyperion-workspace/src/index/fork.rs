// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Copying an index, so that many indexes over the same libraries (one per
//! test workspace) pay for publishing those libraries once.

use super::{IndexInner, WorkspaceIndex};
use std::path::PathBuf;

impl WorkspaceIndex {
    /// A new index for the workspace at `root` that starts with every
    /// declaration, source and revision of this one. The copy is independent:
    /// later changes to either index do not reach the other. Its caches start
    /// empty.
    #[must_use]
    pub fn fork_with_root(&self, root: PathBuf) -> Self {
        let fork = WorkspaceIndex::new(root);
        self.inner.read().copy_into(&mut fork.inner.write());
        fork
    }
}

impl IndexInner {
    /// Copy this state into `target`, keeping `target`'s root and caches. The
    /// pattern names every field, so a new field does not compile until its
    /// copy is decided.
    fn copy_into(&self, target: &mut IndexInner) {
        let IndexInner {
            member_definitions_cache: _,
            root: _,
            root_key: _,
            symbol_locations,
            symbol_usages,
            symbols,
            simple_name_index,
            simple_name_lower_index,
            constructor_index,
            file_symbols,
            file_generic_supertypes,
            symbol_definition_files,
            file_imports,
            file_imported_fqns,
            file_usage_counts,
            file_lexical_identifiers,
            file_method_usages,
            paths,
            next_file_id,
            file_content_cache: _,
            parse_tree_cache: _,
            reverse_dependencies,
            package_index,
            external_file_ids,
            external_source_ids,
            external_source_groups,
            external_source_owner_authorities,
            next_external_source_owner_generation,
            external_source_precedence,
            external_file_id_to_source,
            external_source_generations,
            published_external_source_generations,
            external_source_publications_in_progress,
            next_external_source_generation,
            next_external_id,
            published_revisions,
            next_revision_id,
            workspace_revision,
            last_rebinding_revision,
            displaced_elections,
            inheritance,
            nested_class_index,
            package_to_classes,
            kotlin_type_alias_owners,
            owned_declarations_index,
            fqn_lower_index,
            extension_receiver_index,
            jvm_origin_index,
        } = self;
        target.symbol_locations = symbol_locations.clone();
        target.symbol_usages = symbol_usages.clone();
        target.symbols = symbols.clone();
        target.simple_name_index = simple_name_index.clone();
        target.simple_name_lower_index = simple_name_lower_index.clone();
        target.constructor_index = constructor_index.clone();
        target.file_symbols = file_symbols.clone();
        target.file_generic_supertypes = file_generic_supertypes.clone();
        target.symbol_definition_files = symbol_definition_files.clone();
        target.file_imports = file_imports.clone();
        target.file_imported_fqns = file_imported_fqns.clone();
        target.file_usage_counts = file_usage_counts.clone();
        target.file_lexical_identifiers = file_lexical_identifiers.clone();
        target.file_method_usages = file_method_usages.clone();
        target.paths = paths.clone();
        target.next_file_id = *next_file_id;
        target.reverse_dependencies = reverse_dependencies.clone();
        target.package_index = package_index.clone();
        target.external_file_ids = external_file_ids.clone();
        target.external_source_ids = external_source_ids.clone();
        target.external_source_groups = external_source_groups.clone();
        target.external_source_owner_authorities = external_source_owner_authorities.clone();
        target.next_external_source_owner_generation = *next_external_source_owner_generation;
        target.external_source_precedence = external_source_precedence.clone();
        target.external_file_id_to_source = external_file_id_to_source.clone();
        target.external_source_generations = external_source_generations.clone();
        target.published_external_source_generations =
            published_external_source_generations.clone();
        target.external_source_publications_in_progress =
            external_source_publications_in_progress.clone();
        target.next_external_source_generation = *next_external_source_generation;
        target.next_external_id = *next_external_id;
        target.published_revisions = published_revisions.clone();
        target.next_revision_id = *next_revision_id;
        target.workspace_revision = *workspace_revision;
        target.last_rebinding_revision = *last_rebinding_revision;
        target.displaced_elections = *displaced_elections;
        target.inheritance = inheritance.clone();
        target.nested_class_index = nested_class_index.clone();
        target.package_to_classes = package_to_classes.clone();
        target.kotlin_type_alias_owners = kotlin_type_alias_owners.clone();
        target.owned_declarations_index = owned_declarations_index.clone();
        target.fqn_lower_index = fqn_lower_index.clone();
        target.extension_receiver_index = extension_receiver_index.clone();
        target.jvm_origin_index = jvm_origin_index.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fork_starts_with_the_original_and_then_changes_on_its_own() {
        let original_root = tempfile::tempdir().unwrap();
        let original = WorkspaceIndex::new(original_root.path().to_path_buf());
        original
            .index_file_with_source(
                &original_root.path().join("lib/Shared.java"),
                "package lib; public class Shared {}",
            )
            .unwrap();

        let fork_root = tempfile::tempdir().unwrap();
        let fork = original.fork_with_root(fork_root.path().to_path_buf());
        fork.index_file_with_source(
            &fork_root.path().join("app/OnlyInFork.java"),
            "package app; public class OnlyInFork {}",
        )
        .unwrap();
        original
            .index_file_with_source(
                &original_root.path().join("lib/OnlyInOriginal.java"),
                "package lib; public class OnlyInOriginal {}",
            )
            .unwrap();

        assert!(fork.find_symbol("lib.Shared").is_some());
        assert!(fork.find_symbol("app.OnlyInFork").is_some());
        assert!(fork.find_symbol("lib.OnlyInOriginal").is_none());
        assert!(original.find_symbol("app.OnlyInFork").is_none());
    }
}

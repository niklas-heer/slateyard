//! Publish-time package checks: names, digests, formatting, lints, and dependency locking.
//!
//! Validation never rewrites source. Unformatted input is rejected with diagnostics so the
//! published digest always matches the submitted bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use full_moon::ast::{Ast, Call, Expression, FunctionArgs, Prefix, Suffix, Var, VarExpression};
use full_moon::tokenizer::{TokenReference, TokenType};
use full_moon::visitors::Visitor;
use selene_lib::lints::Severity;
use selene_lib::standard_library::{Field, StandardLibrary};
use selene_lib::{Checker, CheckerConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use slateyard_model::{ErrorCode, LockedDependency, ScriptDiagnostic};
use thiserror::Error;

use crate::{HOST_MODULE, REMOVED_GLOBALS};

/// Maximum package name length in bytes.
pub const MAX_PACKAGE_NAME_LEN: usize = 64;

/// Shipped `selene` standard library additions for the `slateyard` host API.
pub const SLATEYARD_STD_JSON: &str = include_str!("../std/slateyard.json");

/// Package validation failure.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValidationError {
    /// The package name breaks the naming rules.
    #[error("invalid package name {name:?}: {reason}")]
    InvalidName {
        /// Rejected name.
        name: String,
        /// Which rule it broke.
        reason: String,
    },
    /// Syntax, formatting, lint, or `require` checks failed.
    #[error("package failed checks with {} diagnostic(s)", diagnostics.len())]
    LintFailed {
        /// Every finding, sorted by position.
        diagnostics: Vec<ScriptDiagnostic>,
    },
    /// Packages require each other in a cycle.
    #[error("import cycle: {}", cycle.join(" -> "))]
    ImportCycle {
        /// Package names along the cycle; the first name repeats at the end.
        cycle: Vec<String>,
    },
    /// A required package is not published.
    #[error("{required_by} requires unknown package {name:?}")]
    MissingDependency {
        /// Missing package name.
        name: String,
        /// Package whose source requires it.
        required_by: String,
    },
    /// Two packages in the graph lock different revisions of the same library.
    #[error(
        "{required_by} locks {name}@{required}, but the dependency graph already uses {name}@{locked}; republish the libraries against one revision"
    )]
    DependencyConflict {
        /// Library locked twice.
        name: String,
        /// Revision already in the graph.
        locked: u32,
        /// Revision `required_by` locked.
        required: u32,
        /// Package whose lock disagrees.
        required_by: String,
    },
    /// A resolved revision's source does not match its recorded digest.
    #[error("package {name} digest mismatch: recorded {expected}, computed {actual}")]
    DigestMismatch {
        /// Package name.
        name: String,
        /// Digest recorded for the revision.
        expected: String,
        /// Digest computed from its source.
        actual: String,
    },
}

impl ValidationError {
    /// Map this error onto the stable cross-crate [`ErrorCode`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidName { .. } | Self::DependencyConflict { .. } => ErrorCode::InvalidInput,
            Self::LintFailed { .. } | Self::ImportCycle { .. } => ErrorCode::LintFailed,
            Self::MissingDependency { .. } => ErrorCode::NotFound,
            Self::DigestMismatch { .. } => ErrorCode::Internal,
        }
    }
}

/// Outcome of a successful [`validate_package`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedPackage {
    /// Package name.
    pub name: String,
    /// SHA-256 hex digest of the exact source bytes.
    pub digest: String,
    /// Sorted, unique statically required package names (excluding `slateyard`).
    pub dependencies: Vec<String>,
}

/// Check a package name: `[a-z][a-z0-9_.-]*`, at most 64 bytes, no leading or trailing
/// `.`, no `..`, and not the reserved host module name.
///
/// # Errors
/// Returns [`ValidationError::InvalidName`] naming the broken rule.
pub fn validate_package_name(name: &str) -> Result<(), ValidationError> {
    let fail = |reason: &str| {
        Err(ValidationError::InvalidName {
            name: name.to_owned(),
            reason: reason.to_owned(),
        })
    };
    if name.is_empty() {
        return fail("name must not be empty");
    }
    if name.len() > MAX_PACKAGE_NAME_LEN {
        return fail("name must be at most 64 characters");
    }
    if name == HOST_MODULE {
        return fail("name is reserved for the host API");
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        return fail("name must start with a lowercase ASCII letter");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
    {
        return fail("name may only contain a-z, 0-9, '_', '.', and '-'");
    }
    if name.starts_with('.') || name.ends_with('.') {
        return fail("name must not start or end with '.'");
    }
    if name.contains("..") {
        return fail("name must not contain '..'");
    }
    Ok(())
}

/// Prefix of a project-local package address (`local:<name>`).
pub const LOCAL_PREFIX: &str = "local:";

/// Check a package address as written in `require(...)`: a workspace package name, or
/// `local:` followed by a project-local package name.
///
/// # Errors
/// Returns [`ValidationError::InvalidName`] naming the broken rule.
pub fn validate_package_address(address: &str) -> Result<(), ValidationError> {
    validate_package_name(address.strip_prefix(LOCAL_PREFIX).unwrap_or(address))
}

/// Format `source` with `StyLua` (Lua 5.4, default settings), as publish checks expect.
///
/// # Errors
/// Returns [`ValidationError::LintFailed`] with one diagnostic when `StyLua` cannot parse
/// the source.
pub fn format_lua(source: &str) -> Result<String, ValidationError> {
    stylua_lib::format_code(
        source,
        stylua_config(),
        None,
        stylua_lib::OutputVerification::None,
    )
    .map_err(|error| ValidationError::LintFailed {
        diagnostics: vec![diagnostic(1, 1, "stylua", "error", error.to_string())],
    })
}

fn stylua_config() -> stylua_lib::Config {
    stylua_lib::Config {
        syntax: stylua_lib::LuaVersion::Lua54,
        ..stylua_lib::Config::default()
    }
}

/// SHA-256 hex digest of the exact UTF-8 source bytes.
#[must_use]
pub fn source_digest(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in &digest {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Run every publish check on one package source.
///
/// # Errors
/// Returns [`ValidationError::InvalidName`] for a bad name and
/// [`ValidationError::LintFailed`] with all syntax, formatting, lint, and `require`
/// diagnostics otherwise.
pub fn validate_package(name: &str, source: &str) -> Result<ValidatedPackage, ValidationError> {
    validate_package_name(name)?;
    let ast = parse(source).map_err(|diagnostics| ValidationError::LintFailed { diagnostics })?;
    let mut diagnostics = check_format(source);
    diagnostics.extend(lint_ast(source, &ast));
    let requires = collect_requires(source, &ast);
    diagnostics.extend(requires.diagnostics);
    if !diagnostics.is_empty() {
        diagnostics.sort_by_key(|found| (found.line, found.col));
        return Err(ValidationError::LintFailed { diagnostics });
    }
    Ok(ValidatedPackage {
        name: name.to_owned(),
        digest: source_digest(source),
        dependencies: requires.names.into_iter().collect(),
    })
}

/// Compare `source` with its `StyLua` formatting and report the first differing line.
///
/// Returns no diagnostics when the source is already formatted.
#[must_use]
pub fn check_format(source: &str) -> Vec<ScriptDiagnostic> {
    let formatted = match stylua_lib::format_code(
        source,
        stylua_config(),
        None,
        stylua_lib::OutputVerification::None,
    ) {
        Ok(formatted) => formatted,
        Err(error) => return vec![diagnostic(1, 1, "stylua", "error", error.to_string())],
    };
    if formatted == source {
        return Vec::new();
    }
    let mut submitted = source.split('\n');
    let mut expected = formatted.split('\n');
    let mut line: u32 = 1;
    loop {
        match (submitted.next(), expected.next()) {
            (Some(a), Some(b)) if a == b => line = line.saturating_add(1),
            (a, b) => {
                let a = a.unwrap_or("");
                let b = b.unwrap_or("");
                let col = a
                    .chars()
                    .zip(b.chars())
                    .take_while(|(x, y)| x == y)
                    .count()
                    .saturating_add(1);
                let message = format!(
                    "source is not StyLua-formatted; expected this line to read {b:?} (run `slateyard script check --format` or `stylua`)"
                );
                return vec![diagnostic(line, to_u32(col), "stylua", "error", message)];
            }
        }
    }
}

/// Lint `source` with `selene` against the shipped `slateyard` standard library.
///
/// Syntax errors are reported instead of lints when the source does not parse.
#[must_use]
pub fn lint(source: &str) -> Vec<ScriptDiagnostic> {
    match parse(source) {
        Ok(ast) => lint_ast(source, &ast),
        Err(diagnostics) => diagnostics,
    }
}

/// Statically required package names, sorted and unique (excluding `slateyard`).
///
/// # Errors
/// Returns diagnostics for syntax errors, non-literal `require(...)` arguments, invalid
/// package names, and uses of `require` other than a direct call.
pub fn extract_dependencies(source: &str) -> Result<Vec<String>, Vec<ScriptDiagnostic>> {
    let ast = parse(source)?;
    let requires = collect_requires(source, &ast);
    if requires.diagnostics.is_empty() {
        Ok(requires.names.into_iter().collect())
    } else {
        Err(requires.diagnostics)
    }
}

/// Which revision of a package a dependency resolver must return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleRequest<'a> {
    /// A package the root requires directly: its latest published revision.
    Latest(&'a str),
    /// A transitive dependency: exactly the revision a required library locked when it was
    /// published.
    Locked(&'a LockedDependency),
}

impl ModuleRequest<'_> {
    /// Requested package name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Latest(name) => name,
            Self::Locked(lock) => &lock.name,
        }
    }
}

/// A published package revision returned by a dependency resolver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModule {
    /// Package address as written in `require(...)`.
    pub name: String,
    /// Exact revision ID, recorded in the lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<slateyard_model::ScriptRevisionId>,
    /// Revision number to lock.
    pub revision: u32,
    /// Digest recorded for that revision.
    pub digest: String,
    /// Exact source of that revision.
    pub source: String,
    /// The digest-locked dependencies recorded when that revision was published.
    pub dependencies: Vec<LockedDependency>,
}

/// Digest-locked transitive dependency graph of a package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedGraph {
    /// Every transitive dependency, sorted by name.
    pub dependencies: Vec<LockedDependency>,
    /// Source of every transitive dependency by name, ready for
    /// [`ExecutionContext::libraries`](crate::ExecutionContext::libraries).
    pub modules: BTreeMap<String, String>,
}

/// Resolve and lock the transitive dependencies of `root_name`.
///
/// Packages the root requires directly resolve to their latest revision
/// ([`ModuleRequest::Latest`]). Their own dependencies are never re-resolved by name: each
/// library contributes exactly the revisions it locked when it was published
/// ([`ModuleRequest::Locked`]), so publishing a script never silently upgrades what an
/// already-published library was checked against. Every resolved source is re-hashed
/// against its recorded digest.
///
/// # Errors
/// Returns [`ValidationError::ImportCycle`] when packages require each other (including
/// the root itself), [`ValidationError::MissingDependency`] for unknown names,
/// [`ValidationError::DependencyConflict`] when two packages in the graph lock different
/// revisions of one library, and [`ValidationError::DigestMismatch`] when a source or a lock
/// does not match its digest.
pub fn verify_dependency_graph<F>(
    root_name: &str,
    deps: &[String],
    mut resolver: F,
) -> Result<LockedGraph, ValidationError>
where
    F: FnMut(ModuleRequest<'_>) -> Option<ResolvedModule>,
{
    let direct_names = sorted_unique(deps);
    let mut walk = GraphWalk {
        direct: BTreeMap::new(),
        resolved: BTreeMap::new(),
        path: vec![root_name.to_owned()],
    };
    // Resolve every direct requirement first, so a library that locked an older revision of
    // a package the root also requires is caught as a conflict whatever the visit order.
    for name in direct_names.iter().filter(|name| *name != root_name) {
        let module = resolver(ModuleRequest::Latest(name)).ok_or_else(|| {
            ValidationError::MissingDependency {
                name: name.clone(),
                required_by: root_name.to_owned(),
            }
        })?;
        walk.direct.insert(name.clone(), module);
    }
    for name in &direct_names {
        walk.visit(root_name, name, None, &mut resolver)?;
    }
    let mut graph = LockedGraph::default();
    for (name, module) in walk.resolved {
        graph.dependencies.push(LockedDependency {
            name: name.clone(),
            revision: module.revision,
            digest: module.digest,
            revision_id: module.revision_id,
        });
        graph.modules.insert(name, module.source);
    }
    Ok(graph)
}

struct GraphWalk {
    direct: BTreeMap<String, ResolvedModule>,
    resolved: BTreeMap<String, ResolvedModule>,
    path: Vec<String>,
}

/// Check that `module` is exactly the revision `lock` names.
fn check_lock(
    module: &ResolvedModule,
    lock: &LockedDependency,
    required_by: &str,
) -> Result<(), ValidationError> {
    if module.revision != lock.revision {
        return Err(ValidationError::DependencyConflict {
            name: lock.name.clone(),
            locked: module.revision,
            required: lock.revision,
            required_by: required_by.to_owned(),
        });
    }
    if module.digest != lock.digest {
        return Err(ValidationError::DigestMismatch {
            name: lock.name.clone(),
            expected: lock.digest.clone(),
            actual: module.digest.clone(),
        });
    }
    Ok(())
}

impl GraphWalk {
    fn visit<F>(
        &mut self,
        parent: &str,
        name: &str,
        lock: Option<&LockedDependency>,
        resolver: &mut F,
    ) -> Result<(), ValidationError>
    where
        F: FnMut(ModuleRequest<'_>) -> Option<ResolvedModule>,
    {
        if let Some(start) = self.path.iter().position(|entry| entry == name) {
            let mut cycle: Vec<String> = self.path.iter().skip(start).cloned().collect();
            cycle.push(name.to_owned());
            return Err(ValidationError::ImportCycle { cycle });
        }
        if let Some(existing) = self.resolved.get(name) {
            return lock.map_or(Ok(()), |lock| check_lock(existing, lock, parent));
        }
        let module = match (self.direct.get(name), lock) {
            (Some(direct), Some(lock)) => {
                check_lock(direct, lock, parent)?;
                direct.clone()
            }
            (Some(direct), None) => direct.clone(),
            (None, Some(lock)) => {
                let module = resolver(ModuleRequest::Locked(lock)).ok_or_else(|| {
                    ValidationError::MissingDependency {
                        name: name.to_owned(),
                        required_by: parent.to_owned(),
                    }
                })?;
                check_lock(&module, lock, parent)?;
                module
            }
            (None, None) => {
                return Err(ValidationError::MissingDependency {
                    name: name.to_owned(),
                    required_by: parent.to_owned(),
                });
            }
        };
        let actual = source_digest(&module.source);
        if actual != module.digest {
            return Err(ValidationError::DigestMismatch {
                name: name.to_owned(),
                expected: module.digest,
                actual,
            });
        }
        self.path.push(name.to_owned());
        for dependency in &module.dependencies {
            if dependency.name != HOST_MODULE {
                self.visit(name, &dependency.name, Some(dependency), resolver)?;
            }
        }
        self.path.pop();
        self.resolved.insert(name.to_owned(), module);
        Ok(())
    }
}

fn sorted_unique(names: &[String]) -> BTreeSet<String> {
    names
        .iter()
        .filter(|name| name.as_str() != HOST_MODULE)
        .cloned()
        .collect()
}

fn parse(source: &str) -> Result<Ast, Vec<ScriptDiagnostic>> {
    full_moon::parse_fallible(source, full_moon::LuaVersion::lua54())
        .into_result()
        .map_err(|errors| {
            errors
                .iter()
                .map(|error| {
                    let (start, _) = error.range();
                    let (line, col) = line_col(source, start.bytes());
                    diagnostic(
                        line,
                        col,
                        "syntax",
                        "error",
                        error.error_message().into_owned(),
                    )
                })
                .collect()
        })
}

fn standard_library() -> Option<StandardLibrary> {
    let mut library = StandardLibrary::from_name("lua53")?;
    library.globals.retain(|name, _| {
        let root = name.split('.').next().unwrap_or(name);
        !REMOVED_GLOBALS.contains(&root) && name != "string.dump"
    });
    let additions: BTreeMap<String, Field> = serde_json::from_str(SLATEYARD_STD_JSON).ok()?;
    library.globals.extend(additions);
    library.lua_versions = vec![selene_lib::standard_library::LuaVersion::Lua54];
    Some(library)
}

static CHECKER: LazyLock<Result<Checker<serde_json::Value>, String>> = LazyLock::new(|| {
    let library = standard_library().ok_or("the slateyard standard library failed to load")?;
    Checker::new(CheckerConfig::default(), library).map_err(|error| error.to_string())
});

fn lint_ast(source: &str, ast: &Ast) -> Vec<ScriptDiagnostic> {
    let checker = match CHECKER.as_ref() {
        Ok(checker) => checker,
        Err(error) => return vec![diagnostic(1, 1, "selene", "error", error.clone())],
    };
    checker
        .test_on(ast)
        .into_iter()
        .filter_map(|found| {
            let severity = match found.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Allow => return None,
            };
            let finding = found.diagnostic;
            let (start, _) = finding.primary_label.range;
            let (line, col) = line_col(source, usize::try_from(start).unwrap_or(usize::MAX));
            let mut message = finding.message;
            if finding.code == "undefined_variable" && removed_global_named(&message) {
                message.push_str(" (removed from the Slateyard sandbox)");
            }
            Some(diagnostic(line, col, finding.code, severity, message))
        })
        .collect()
}

fn removed_global_named(message: &str) -> bool {
    message
        .split('`')
        .nth(1)
        .is_some_and(|name| REMOVED_GLOBALS.contains(&name))
}

#[derive(Default)]
struct RequireCollector<'a> {
    source: &'a str,
    names: BTreeSet<String>,
    diagnostics: Vec<ScriptDiagnostic>,
}

impl RequireCollector<'_> {
    fn report(&mut self, token: &TokenReference, rule: &str, message: String) {
        let (line, col) = line_col(self.source, token.start_position().bytes());
        self.diagnostics
            .push(diagnostic(line, col, rule, "error", message));
    }

    fn check_call<'s>(&mut self, prefix: &Prefix, mut suffixes: impl Iterator<Item = &'s Suffix>) {
        let Prefix::Name(token) = prefix else {
            return;
        };
        if !is_require(token) {
            return;
        }
        let Some(Suffix::Call(Call::AnonymousCall(args))) = suffixes.next() else {
            self.report(
                token,
                "invalid_require",
                "`require` must be called directly with a string literal".to_owned(),
            );
            return;
        };
        let literal = match args {
            FunctionArgs::String(literal) => Some(literal),
            FunctionArgs::Parentheses { arguments, .. } => {
                let mut iter = arguments.iter();
                match (iter.next(), iter.next()) {
                    (Some(Expression::String(literal)), None) => Some(literal),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(literal) = literal else {
            self.report(
                token,
                "dynamic_require",
                "`require` takes exactly one string literal so dependencies can be locked at publish time"
                    .to_owned(),
            );
            return;
        };
        let TokenType::StringLiteral { literal: name, .. } = literal.token_type() else {
            return;
        };
        let name = name.to_string();
        if name == HOST_MODULE {
            return;
        }
        if let Err(error) = validate_package_address(&name) {
            self.report(literal, "invalid_require", error.to_string());
            return;
        }
        self.names.insert(name);
    }
}

fn is_require(token: &TokenReference) -> bool {
    matches!(token.token_type(), TokenType::Identifier { identifier } if identifier.as_str() == "require")
}

impl Visitor for RequireCollector<'_> {
    fn visit_function_call(&mut self, node: &full_moon::ast::FunctionCall) {
        self.check_call(node.prefix(), node.suffixes());
    }

    fn visit_var_expression(&mut self, node: &VarExpression) {
        self.check_call(node.prefix(), node.suffixes());
    }

    fn visit_var(&mut self, node: &Var) {
        if let Var::Name(token) = node
            && is_require(token)
        {
            self.report(
                token,
                "invalid_require",
                "`require` must be called directly with a string literal".to_owned(),
            );
        }
    }
}

struct Requires {
    names: BTreeSet<String>,
    diagnostics: Vec<ScriptDiagnostic>,
}

fn collect_requires(source: &str, ast: &Ast) -> Requires {
    let mut collector = RequireCollector {
        source,
        ..RequireCollector::default()
    };
    collector.visit_ast(ast);
    Requires {
        names: collector.names,
        diagnostics: collector.diagnostics,
    }
}

/// 1-based line and column (in Unicode scalar values) of a byte offset.
fn line_col(source: &str, byte: usize) -> (u32, u32) {
    let mut line: u32 = 1;
    let mut col: u32 = 1;
    for (index, character) in source.char_indices() {
        if index >= byte {
            break;
        }
        if character == '\n' {
            line = line.saturating_add(1);
            col = 1;
        } else {
            col = col.saturating_add(1);
        }
    }
    (line, col)
}

fn to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn diagnostic(
    line: u32,
    col: u32,
    rule: &str,
    severity: &str,
    message: String,
) -> ScriptDiagnostic {
    ScriptDiagnostic {
        line,
        col,
        rule: rule.to_owned(),
        severity: severity.to_owned(),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_follow_the_rules() {
        for good in ["lib.cards", "review.handoff", "a", "x-1_y.z"] {
            assert!(validate_package_name(good).is_ok(), "{good}");
        }
        let long = "a".repeat(65);
        for bad in [
            "",
            "slateyard",
            "Lib",
            "1lib",
            "lib..cards",
            "lib.",
            "lib/cards",
            "_x",
            &long,
        ] {
            assert!(validate_package_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn digest_is_sha256_hex_of_exact_bytes() {
        assert_eq!(
            source_digest(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_ne!(source_digest("return 1\n"), source_digest("return 1\r\n"));
    }

    #[test]
    fn line_col_counts_characters() {
        assert_eq!(line_col("ab\nc😀d", 0), (1, 1));
        assert_eq!(line_col("ab\nc😀d", 3), (2, 1));
        assert_eq!(line_col("ab\nc😀d", 8), (2, 3));
    }
}

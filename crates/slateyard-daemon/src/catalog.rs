//! Built-in `std.*` Lua packages, seeded into the workspace when the daemon starts.
//!
//! The metadata (title, trigger, suggested schedule) lives in
//! [`slateyard_model::STARTER_AUTOMATIONS`]; this module holds the sources. Seeding is
//! idempotent: an unchanged source publishes nothing, and a changed source publishes the
//! next revision, so hooks and schedules pinned to an older revision keep running it.

/// One built-in package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinScript {
    /// Workspace package name (always `std.*`).
    pub name: &'static str,
    /// Lua 5.4 source, `StyLua`-formatted and `selene`-clean.
    pub source: &'static str,
}

/// Every built-in package, in the order of [`slateyard_model::STARTER_AUTOMATIONS`].
pub const BUILTIN_SCRIPTS: &[BuiltinScript] = &[
    BuiltinScript {
        name: "std.finish",
        source: include_str!("../catalog/finish.lua"),
    },
    BuiltinScript {
        name: "std.result_gate",
        source: include_str!("../catalog/result_gate.lua"),
    },
    BuiltinScript {
        name: "std.review_flag",
        source: include_str!("../catalog/review_flag.lua"),
    },
    BuiltinScript {
        name: "std.lease_expired_triage",
        source: include_str!("../catalog/lease_expired_triage.lua"),
    },
    BuiltinScript {
        name: "std.stale_sweep",
        source: include_str!("../catalog/stale_sweep.lua"),
    },
    BuiltinScript {
        name: "std.maintenance_digest",
        source: include_str!("../catalog/maintenance_digest.lua"),
    },
];

#[cfg(test)]
mod tests {
    use slateyard_lua::{format_lua, validate_package};
    use slateyard_model::STARTER_AUTOMATIONS;

    use super::*;

    #[test]
    fn every_starter_automation_has_a_source_in_the_same_order() {
        let names: Vec<_> = BUILTIN_SCRIPTS.iter().map(|script| script.name).collect();
        let starters: Vec<_> = STARTER_AUTOMATIONS
            .iter()
            .map(|starter| starter.name)
            .collect();
        assert_eq!(names, starters);
    }

    #[test]
    fn every_builtin_passes_the_publish_checks() {
        for script in BUILTIN_SCRIPTS {
            let formatted = format_lua(script.source).expect("formats");
            assert_eq!(
                formatted, script.source,
                "{} is not StyLua-formatted; expected:\n{formatted}",
                script.name
            );
            let checked = validate_package(script.name, script.source);
            assert!(checked.is_ok(), "{}: {checked:?}", script.name);
            assert!(
                checked.is_ok_and(|package| package.dependencies.is_empty()),
                "built-ins require nothing but the host API"
            );
        }
    }
}

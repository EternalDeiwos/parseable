// SPDX-License-Identifier: AGPL-3.0-or-later

//! The policy file: rules that turn the claims of a token into grants.
//! See the section "Policy file" of `FORK_DESIGN.md`.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::limits;
use super::source::{Grants, MatchOp, Matcher, parse_selector};

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("cannot read the policy file: {0}")]
    Read(#[from] std::io::Error),
    #[error("the policy file is not valid: {0}")]
    Format(#[from] serde_json::Error),
    #[error("rule {rule}: {reason}")]
    Rule { rule: usize, reason: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    rules: Vec<RuleFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    when: Vec<Condition>,
    allow: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Condition {
    claim: String,
    equals: Option<Value>,
    contains: Option<Value>,
}

impl Condition {
    /// A claim that is absent or null fails each condition.
    fn holds(&self, claims: &Value) -> bool {
        let Some(value) = claims.pointer(&self.claim).filter(|v| !v.is_null()) else {
            return false;
        };
        match (&self.equals, &self.contains) {
            (Some(expected), _) => value == expected,
            (_, Some(element)) => value.as_array().is_some_and(|a| a.contains(element)),
            (None, None) => true,
        }
    }
}

/// A matcher value: a literal, or text with one variable `${P}`, where `P`
/// is a JSON Pointer into the claims.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Template {
    Literal(String),
    Variable {
        prefix: String,
        pointer: String,
        suffix: String,
    },
}

impl Template {
    fn parse(value: &str) -> Result<Self, String> {
        let Some((prefix, rest)) = value.split_once("${") else {
            return Ok(Template::Literal(value.to_owned()));
        };
        let Some((pointer, suffix)) = rest.split_once('}') else {
            return Err(format!("the variable in {value:?} has no closing brace"));
        };
        if suffix.contains("${") {
            return Err(format!("{value:?} holds more than one variable"));
        }
        if !pointer.starts_with('/') {
            return Err(format!("the variable {pointer:?} is not a JSON Pointer"));
        }
        Ok(Template::Variable {
            prefix: prefix.to_owned(),
            pointer: pointer.to_owned(),
            suffix: suffix.to_owned(),
        })
    }
}

#[derive(Debug)]
struct TemplateMatcher {
    name: String,
    op: MatchOp,
    value: Template,
}

impl TemplateMatcher {
    /// The matcher for the claims, or `None` when the variable has no
    /// usable value.
    fn expand(&self, claims: &Value) -> Option<Matcher> {
        let (prefix, pointer, suffix) = match &self.value {
            Template::Literal(value) => return Some(Matcher::new(&self.name, self.op, value)),
            Template::Variable {
                prefix,
                pointer,
                suffix,
            } => (prefix, pointer, suffix),
        };
        let values = usable_values(claims.pointer(pointer)?)?;
        let alternatives = |values: &[String]| {
            let escaped: Vec<String> = values.iter().map(|v| regex::escape(v)).collect();
            format!("(?:{})", escaped.join("|"))
        };
        let (op, value) = match (self.op, values.as_slice()) {
            (MatchOp::Equal | MatchOp::NotEqual, [one]) => {
                (self.op, format!("{prefix}{one}{suffix}"))
            }
            (MatchOp::Equal | MatchOp::NotEqual, many) => {
                let whole: Vec<String> = many
                    .iter()
                    .map(|v| format!("{prefix}{v}{suffix}"))
                    .collect();
                let op = match self.op {
                    MatchOp::Equal => MatchOp::RegexEqual,
                    _ => MatchOp::RegexNotEqual,
                };
                (op, alternatives(&whole))
            }
            // In a regex matcher, the prefix and the suffix are regex text.
            (MatchOp::RegexEqual | MatchOp::RegexNotEqual, values) => {
                (self.op, format!("{prefix}{}{suffix}", alternatives(values)))
            }
        };
        Some(Matcher::new(&self.name, op, value))
    }
}

/// The values of a claim for a variable. A string gives one value, an
/// integer gives its decimal text, and an array gives its elements. All
/// other values, an empty string, and an empty or too long array are not
/// usable.
fn usable_values(claim: &Value) -> Option<Vec<String>> {
    let scalar = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    };
    match claim {
        Value::Array(items) if !items.is_empty() && items.len() <= limits::MAX_VARIABLE_VALUES => {
            items.iter().map(scalar).collect()
        }
        Value::Array(_) => None,
        other => scalar(other).map(|v| vec![v]),
    }
}

#[derive(Debug)]
struct Rule {
    when: Vec<Condition>,
    allow: Vec<Vec<TemplateMatcher>>,
}

impl Rule {
    fn parse(file: RuleFile) -> Result<Self, String> {
        for condition in &file.when {
            if !condition.claim.starts_with('/') {
                return Err(format!(
                    "the claim {:?} is not a JSON Pointer",
                    condition.claim
                ));
            }
            if condition.equals.is_some() && condition.contains.is_some() {
                return Err("a condition has both `equals` and `contains`".into());
            }
        }
        let allow = file
            .allow
            .iter()
            .map(|selector| parse_allow(selector))
            .collect::<Result<_, _>>()?;
        Ok(Rule {
            when: file.when,
            allow,
        })
    }

    /// A rule without a condition, with a selector that has no matcher
    /// other than `__name__`, gives all series of its metrics to each valid
    /// token. `{__name__=~'.+'}` in such a rule opens all data.
    fn opens_metrics_to_all(&self) -> bool {
        self.when.is_empty()
            && self
                .allow
                .iter()
                .any(|set| set.iter().all(|m| m.name == "__name__"))
    }

    /// The matcher sets of the rule, or `None` when the rule does not apply
    /// or is dropped.
    fn grants(&self, claims: &Value) -> Option<Vec<Vec<Matcher>>> {
        if !self.when.iter().all(|c| c.holds(claims)) {
            return None;
        }
        self.allow
            .iter()
            .map(|set| set.iter().map(|m| m.expand(claims)).collect())
            .collect()
    }
}

/// Parses one selector of `allow`. The parser reads the selector text
/// once. A variable is replaced in the parsed value, never in the text.
fn parse_allow(selector: &str) -> Result<Vec<TemplateMatcher>, String> {
    let matchers = parse_selector(selector).map_err(|e| format!("{selector:?}: {e}"))?;
    if matchers.is_empty() {
        return Err(format!("the selector {selector:?} has no matcher"));
    }
    matchers
        .into_iter()
        .map(|m| {
            let value = Template::parse(&m.value)?;
            // A regex must compile with any value of the variable. The
            // expansion escapes each value, so one plain value is enough.
            let probe = match &value {
                Template::Literal(v) => v.clone(),
                Template::Variable { prefix, suffix, .. } => format!("{prefix}(?:x){suffix}"),
            };
            Matcher::new(&m.name, m.op, probe)
                .validate()
                .map_err(|e| format!("{selector:?}: {e}"))?;
            Ok(TemplateMatcher {
                name: m.name,
                op: m.op,
                value,
            })
        })
        .collect()
}

/// The parsed policy.
#[derive(Debug)]
pub struct Policy {
    rules: Vec<Rule>,
}

impl Policy {
    /// Reads the policy file. Each error stops the server at startup.
    pub fn load(path: &Path) -> Result<Self, PolicyError> {
        Self::parse(&std::fs::read_to_string(path)?)
    }

    pub fn parse(text: &str) -> Result<Self, PolicyError> {
        let file: File = serde_json::from_str(text)?;
        if file.version != 1 {
            return Err(PolicyError::Rule {
                rule: 0,
                reason: format!("version {} is not supported", file.version),
            });
        }
        let rules = file
            .rules
            .into_iter()
            .enumerate()
            .map(|(rule, r)| Rule::parse(r).map_err(|reason| PolicyError::Rule { rule, reason }))
            .collect::<Result<Vec<_>, _>>()?;
        for (index, _) in rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.opens_metrics_to_all())
        {
            tracing::warn!(
                "prom: policy rule {index} has no condition and no label matcher: \
                 each valid token reads all series of its metrics"
            );
        }
        Ok(Policy { rules })
    }

    /// The grants for the claims of a token, and the indexes of the rules
    /// that gave them.
    pub fn grants(&self, claims: &Value) -> (Grants, Vec<usize>) {
        let mut sets = Vec::new();
        let mut applied = Vec::new();
        for (index, rule) in self.rules.iter().enumerate() {
            if let Some(granted) = rule.grants(claims) {
                sets.extend(granted);
                applied.push(index);
            }
        }
        (Grants::new(sets), applied)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn policy(rules: Value) -> Policy {
        Policy::parse(&json!({"version": 1, "rules": rules}).to_string()).unwrap()
    }

    fn m(name: &str, op: MatchOp, value: &str) -> Matcher {
        Matcher::new(name, op, value)
    }

    fn sets(policy: &Policy, claims: Value) -> Grants {
        policy.grants(&claims).0
    }

    #[test]
    fn a_selector_without_a_name_applies_to_each_metric() {
        let policy = policy(json!([{"when": [], "allow": ["{guild='${/active_guild}'}"]}]));
        assert_eq!(
            sets(&policy, json!({"active_guild": "9001"})),
            Grants::new(vec![vec![m("guild", MatchOp::Equal, "9001")]])
        );
    }

    #[test]
    fn scalars_and_arrays_expand() {
        let policy = policy(json!([{"when": [], "allow": [
            "m_ok{guild='${/g}'}",
            "m_ok{guild!='${/g}'}",
            "m_ok{job=~'custos-${/g}'}",
        ]}]));
        let name = || m("__name__", MatchOp::Equal, "m_ok");
        assert_eq!(
            sets(&policy, json!({"g": 9001})),
            Grants::new(vec![
                vec![m("guild", MatchOp::Equal, "9001"), name()],
                vec![m("guild", MatchOp::NotEqual, "9001"), name()],
                vec![m("job", MatchOp::RegexEqual, "custos-(?:9001)"), name()],
            ])
        );
        assert_eq!(
            sets(&policy, json!({"g": ["a", "b"]})),
            Grants::new(vec![
                vec![m("guild", MatchOp::RegexEqual, "(?:a|b)"), name()],
                vec![m("guild", MatchOp::RegexNotEqual, "(?:a|b)"), name()],
                vec![m("job", MatchOp::RegexEqual, "custos-(?:a|b)"), name()],
            ])
        );
    }

    #[test]
    fn claim_values_stay_literal() {
        let policy = policy(json!([{"when": [], "allow": [
            "{guild='${/g}'}",
            "{guild=~'${/g}'}",
        ]}]));
        assert_eq!(
            sets(&policy, json!({"g": ".*|x"})),
            Grants::new(vec![
                vec![m("guild", MatchOp::Equal, ".*|x")],
                vec![m("guild", MatchOp::RegexEqual, r"(?:\.\*\|x)")],
            ])
        );
        assert_eq!(
            sets(&policy, json!({"g": [".*", "x"]})).clone(),
            Grants::new(vec![
                vec![m("guild", MatchOp::RegexEqual, r"(?:\.\*|x)")],
                vec![m("guild", MatchOp::RegexEqual, r"(?:\.\*|x)")],
            ])
        );
    }

    /// A Discord guild ID (a snowflake) is an unsigned 64-bit integer. It
    /// must stay exact: two IDs that differ in the last digit are two guilds.
    #[test]
    fn a_snowflake_claim_stays_exact() {
        let policy = policy(json!([{"when": [], "allow": ["{guild='${/g}'}"]}]));
        let guild = |value: &str| Grants::new(vec![vec![m("guild", MatchOp::Equal, value)]]);
        // A string, as a Keycloak user attribute gives it.
        assert_eq!(
            sets(&policy, json!({"g": "1234567890123456789"})),
            guild("1234567890123456789")
        );
        // A JSON number above i64::MAX. serde_json reads it as u64, exactly.
        let claims: Value = serde_json::from_str(r#"{"g": 18446744073709551615}"#).unwrap();
        assert_eq!(sets(&policy, claims), guild("18446744073709551615"));
        let claims: Value = serde_json::from_str(r#"{"g": 1234567890123456789}"#).unwrap();
        assert_eq!(sets(&policy, claims), guild("1234567890123456789"));
        // A float cannot hold a snowflake exactly, so it is not usable.
        for text in [
            r#"{"g": 1.2345678901234568e18}"#,
            r#"{"g": 1234567890123456789.0}"#,
        ] {
            let claims: Value = serde_json::from_str(text).unwrap();
            assert_eq!(sets(&policy, claims), Grants::default(), "{text}");
        }
    }

    #[test]
    fn a_value_that_is_not_usable_drops_the_rule() {
        let policy = policy(json!([{"when": [], "allow": ["{guild='${/g}'}"]}]));
        let too_many: Vec<String> = (0..=limits::MAX_VARIABLE_VALUES)
            .map(|i| i.to_string())
            .collect();
        for g in [
            Value::Null,
            json!(true),
            json!(1.5),
            json!({"a": "b"}),
            json!([]),
            json!(""),
            json!(["a", ""]),
            json!(["a", 1.5]),
            json!(too_many),
        ] {
            assert_eq!(sets(&policy, json!({"g": g})), Grants::default(), "{g}");
        }
        assert_eq!(sets(&policy, json!({})), Grants::default(), "absent");
    }

    #[test]
    fn a_dropped_rule_does_not_affect_other_rules() {
        let policy = policy(json!([
            {"when": [], "allow": ["{guild='${/missing}'}"]},
            {"when": [], "allow": ["{guild='${/g}'}", "{x='${/missing}'}"]},
            {"when": [], "allow": ["m_ok"]},
        ]));
        let (grants, rules) = policy.grants(&json!({"g": "9001"}));
        assert_eq!(rules, [2]);
        assert_eq!(
            grants,
            Grants::new(vec![vec![m("__name__", MatchOp::Equal, "m_ok")]])
        );
    }

    #[test]
    fn conditions_select_rules() {
        let policy = policy(json!([
            {"when": [{"claim": "/discord_id"}], "allow": ["a"]},
            {"when": [{"claim": "/roles", "contains": "metrics-admin"}], "allow": ["b"]},
            {"when": [{"claim": "/tier", "equals": 2}], "allow": ["c"]},
        ]));
        let rules = |claims: Value| policy.grants(&claims).1;
        assert_eq!(rules(json!({})), Vec::<usize>::new());
        assert_eq!(rules(json!({"discord_id": null})), Vec::<usize>::new());
        assert_eq!(rules(json!({"discord_id": "1"})), [0]);
        assert_eq!(rules(json!({"roles": ["x", "metrics-admin"]})), [1]);
        assert_eq!(
            rules(json!({"roles": "metrics-admin"})),
            Vec::<usize>::new()
        );
        assert_eq!(rules(json!({"tier": 2})), [2]);
        assert_eq!(rules(json!({"tier": "2"})), Vec::<usize>::new());
    }

    /// The admin override of FORK_DESIGN.md: a selector without a metric
    /// name and with a regex on `__name__`, under a condition on a role.
    fn admin_policy() -> Policy {
        policy(json!([
            {"when": [], "allow": ["{guild='${/active_guild}'}"]},
            {"when": [{"claim": "/realm_access/roles", "contains": "metrics-admin"}],
             "allow": ["{__name__=~'.+'}"]},
        ]))
    }

    #[test]
    fn the_admin_rule_grants_all_metrics_with_the_role() {
        let (grants, rules) =
            admin_policy().grants(&json!({"realm_access": {"roles": ["x", "metrics-admin"]}}));
        assert_eq!(rules, [1]);
        assert_eq!(
            grants,
            Grants::new(vec![vec![m("__name__", MatchOp::RegexEqual, ".+")]])
        );
    }

    #[test]
    fn the_admin_rule_grants_nothing_without_the_role() {
        for claims in [
            json!({}),
            json!({"realm_access": {}}),
            json!({"realm_access": {"roles": []}}),
            json!({"realm_access": {"roles": ["default-roles-prom-test"]}}),
            json!({"realm_access": {"roles": "metrics-admin"}}),
            json!({"realm_access": "metrics-admin"}),
            json!({"realm_access": ["metrics-admin"]}),
            json!({"metrics-admin": true}),
        ] {
            assert_eq!(
                admin_policy().grants(&claims),
                (Grants::default(), vec![]),
                "{claims}"
            );
        }
    }

    #[test]
    fn the_guild_rule_and_the_admin_rule_add_up() {
        let claims = json!({"active_guild": "9001", "realm_access": {"roles": ["metrics-admin"]}});
        let (grants, rules) = admin_policy().grants(&claims);
        assert_eq!(rules, [0, 1]);
        assert_eq!(
            grants,
            Grants::new(vec![
                vec![m("guild", MatchOp::Equal, "9001")],
                vec![m("__name__", MatchOp::RegexEqual, ".+")],
            ])
        );
    }

    #[test]
    fn a_rule_open_to_each_token_is_detected() {
        let open = |rule: Value| policy(json!([rule])).rules[0].opens_metrics_to_all();
        assert!(open(json!({"when": [], "allow": ["{__name__=~'.+'}"]})));
        assert!(open(json!({"when": [], "allow": ["m_ok"]})));
        assert!(!open(json!({"when": [], "allow": ["{guild='${/g}'}"]})));
        assert!(!open(json!({"when": [], "allow": ["m_ok{guild='${/g}'}"]})));
        assert!(!open(
            json!({"when": [{"claim": "/r"}], "allow": ["{__name__=~'.+'}"]})
        ));
    }

    #[test]
    fn file_errors_are_refused() {
        let bad = [
            json!({"version": 2, "rules": []}),
            json!({"version": 1, "rules": [], "extra": 1}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["a"], "deny": []}]}),
            json!({"version": 1, "rules": [{"when": [{"claim": "x"}], "allow": ["a"]}]}),
            json!({"version": 1, "rules": [{"when": [{"claim": "/x", "equals": 1, "contains": 1}], "allow": ["a"]}]}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["{a='${/x}${/y}'}"]}]}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["{a='${x}'}"]}]}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["{a='${/x'}"]}]}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["{a=~'('}"]}]}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["{a=~'(${/x}'}"]}]}),
            json!({"version": 1, "rules": [{"when": [], "allow": ["sum(a)"]}]}),
        ];
        for file in bad {
            assert!(Policy::parse(&file.to_string()).is_err(), "{file}");
        }
    }
}

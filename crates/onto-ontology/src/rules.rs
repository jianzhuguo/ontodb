// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! OWL-lite inference rules.
//!
//! Implements the core OWL 2 RL rule subset for lightweight reasoning:
//! - Cax-sco: subclass type propagation
//! - Cax-eqc: equivalent class propagation
//! - prp-spo: subproperty propagation
//! - prp-eqp: equivalent property propagation
//! - prp-inv: inverse property inference
//! - prp-trp: transitive property closure
//! - prp-symp: symmetric property inference

use crate::model::{Ontology, Triple};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Identifies which rule produced an inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleId {
    /// Subclass propagation: x type A, A subClassOf B -> x type B
    CaxSco,
    /// Equivalent class: x type A, A equiv B -> x type B
    CaxEqc,
    /// Subproperty: x P y, P subPropOf Q -> x Q y
    PrpSpo,
    /// Equivalent property: x P y, P equivProp Q -> x Q y
    PrpEqp,
    /// Inverse property: x P y, P inverseOf Q -> y Q x
    PrpInv,
    /// Transitive property: x P y, y P z -> x P z
    PrpTrp,
    /// Symmetric property: x P y -> y P x
    PrpSymp,
    /// State machine reachability: Transition(from=A,to=B) => A reachable B,
    /// then transitive closure (no self-loops).
    StateReach,
}

/// An inference rule that operates on an ontology and a set of known triples.
pub trait Rule: Send + Sync {
    fn id(&self) -> RuleId;
    /// Apply the rule. `facts` is the full known set; `new_facts` is the subset
    /// added in the previous iteration (empty on first call).
    /// Rules that can be incremental should extend only from `new_facts`;
    /// others can fall back to scanning `facts`.
    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple>;
}

/// Cax-sco: Subclass type propagation.
///
/// If `x rdf:type A` and `A rdfs:subClassOf B`, then `x rdf:type B`.
pub struct CaxSco;

impl Rule for CaxSco {
    fn id(&self) -> RuleId {
        RuleId::CaxSco
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        let mut inferred = Vec::new();
        // Incremental: only process new rdf:type facts
        let source: Vec<&Triple> = if new_facts.is_empty() {
            facts.iter().collect()
        } else {
            new_facts
                .iter()
                .filter(|t| t.predicate == "rdf:type")
                .collect()
        };
        for fact in source {
            if fact.predicate != "rdf:type" {
                continue;
            }
            let superclasses = ontology.get_all_superclasses(&fact.object);
            for sup in &superclasses {
                let t = Triple::type_of(&fact.subject, sup);
                if !facts.contains(&t) {
                    inferred.push(t);
                }
            }
        }
        inferred
    }
}

/// Cax-eqc: Equivalent class propagation.
///
/// If `x rdf:type A` and `A owl:equivalentClass B`, then `x rdf:type B`.
pub struct CaxEqc;

impl Rule for CaxEqc {
    fn id(&self) -> RuleId {
        RuleId::CaxEqc
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        let mut inferred = Vec::new();
        let source: Vec<&Triple> = if new_facts.is_empty() {
            facts.iter().collect()
        } else {
            new_facts
                .iter()
                .filter(|t| t.predicate == "rdf:type")
                .collect()
        };
        for fact in source {
            if fact.predicate != "rdf:type" {
                continue;
            }
            if let Some(class) = ontology.classes.get(&fact.object) {
                for equiv in &class.equivalent_classes {
                    let t = Triple::type_of(&fact.subject, equiv);
                    if !facts.contains(&t) {
                        inferred.push(t);
                    }
                }
            }
        }
        inferred
    }
}

/// Prp-spo: Subproperty propagation.
///
/// If `x P y` and `P rdfs:subPropertyOf Q`, then `x Q y`.
pub struct PrpSpo;

impl Rule for PrpSpo {
    fn id(&self) -> RuleId {
        RuleId::PrpSpo
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        let mut inferred = Vec::new();
        let source: Vec<&Triple> = if new_facts.is_empty() {
            facts.iter().collect()
        } else {
            new_facts
                .iter()
                .filter(|t| t.predicate != "rdf:type")
                .collect()
        };
        for fact in source {
            if fact.predicate == "rdf:type" {
                continue;
            }
            collect_superproperties(ontology, &fact.predicate, &mut |super_prop| {
                let t = Triple::new(&fact.subject, super_prop, &fact.object);
                if !facts.contains(&t) {
                    inferred.push(t);
                }
            });
        }
        inferred
    }
}

/// Recursively collects all superproperties of a given property.
fn collect_superproperties(ontology: &Ontology, prop: &str, visitor: &mut dyn FnMut(&str)) {
    let mut visited = HashSet::new();
    collect_superproperties_inner(ontology, prop, &mut visited, visitor);
}

fn collect_superproperties_inner(
    ontology: &Ontology,
    prop: &str,
    visited: &mut HashSet<String>,
    visitor: &mut dyn FnMut(&str),
) {
    if !visited.insert(prop.to_string()) {
        return;
    }
    if let Some(prop_def) = ontology.properties.get(prop) {
        for sup in &prop_def.subproperty_of {
            visitor(sup);
            collect_superproperties_inner(ontology, sup, visited, visitor);
        }
    }
}

/// Prp-eqp: Equivalent property propagation.
///
/// If `x P y` and `P owl:equivalentProperty Q`, then `x Q y`.
pub struct PrpEqp;

impl Rule for PrpEqp {
    fn id(&self) -> RuleId {
        RuleId::PrpEqp
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        let mut inferred = Vec::new();
        let source: Vec<&Triple> = if new_facts.is_empty() {
            facts.iter().collect()
        } else {
            new_facts
                .iter()
                .filter(|t| t.predicate != "rdf:type")
                .collect()
        };
        for fact in source {
            if fact.predicate == "rdf:type" {
                continue;
            }
            if let Some(prop_def) = ontology.properties.get(&fact.predicate) {
                for equiv in &prop_def.equivalent_properties {
                    let t = Triple::new(&fact.subject, equiv, &fact.object);
                    if !facts.contains(&t) {
                        inferred.push(t);
                    }
                }
            }
        }
        inferred
    }
}

/// Prp-inv: Inverse property inference.
///
/// If `x P y` and `P owl:inverseOf Q`, then `y Q x`.
pub struct PrpInv;

impl Rule for PrpInv {
    fn id(&self) -> RuleId {
        RuleId::PrpInv
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        // Pre-compute reverse index: inverse_of target -> list of property names
        // This avoids O(facts × properties) full scan
        let mut reverse_index: HashMap<&str, Vec<&str>> = HashMap::new();
        for (name, prop_def) in &ontology.properties {
            if let Some(ref inverse) = prop_def.inverse_of {
                reverse_index
                    .entry(inverse.as_str())
                    .or_default()
                    .push(name);
            }
        }

        let mut inferred = Vec::new();
        let source: Vec<&Triple> = if new_facts.is_empty() {
            facts.iter().collect()
        } else {
            new_facts
                .iter()
                .filter(|t| t.predicate != "rdf:type")
                .collect()
        };
        for fact in source {
            if fact.predicate == "rdf:type" {
                continue;
            }
            // Check if this property has a direct inverse
            if let Some(prop_def) = ontology.properties.get(&fact.predicate) {
                if let Some(ref inverse) = prop_def.inverse_of {
                    let t = Triple::new(&fact.object, inverse, &fact.subject);
                    if !facts.contains(&t) {
                        inferred.push(t);
                    }
                }
            }
            // Check reverse index for properties that have this predicate as their inverse
            if let Some(inverse_props) = reverse_index.get(fact.predicate.as_str()) {
                for &prop_name in inverse_props {
                    let t = Triple::new(&fact.object, prop_name, &fact.subject);
                    if !facts.contains(&t) {
                        inferred.push(t);
                    }
                }
            }
        }
        inferred
    }
}

/// Prp-trp: Transitive property closure.
///
/// If `x P y` and `y P z` and `P` is transitive, then `x P z`.
///
/// Incremental optimization: on iterations after the first, only extend
/// from new facts. For each new (a, b), look up all (b, c) in the full set
/// to infer (a, c), and all (z, a) to infer (z, b).
pub struct PrpTrp;

impl Rule for PrpTrp {
    fn id(&self) -> RuleId {
        RuleId::PrpTrp
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        let mut inferred = Vec::new();

        // Identify transitive predicates once
        let transitive_preds: Vec<&str> = ontology
            .properties
            .iter()
            .filter(|(_, p)| p.is_transitive)
            .map(|(name, _)| name.as_str())
            .collect();

        if transitive_preds.is_empty() {
            return inferred;
        }

        if new_facts.is_empty() {
            // First iteration: build obj_map from all facts, then do one-hop extension
            let mut obj_map: std::collections::HashMap<&str, Vec<&str>> =
                std::collections::HashMap::new();
            for fact in facts {
                if transitive_preds.contains(&fact.predicate.as_str()) {
                    obj_map
                        .entry(fact.subject.as_str())
                        .or_default()
                        .push(fact.object.as_str());
                }
            }
            // Iterate facts directly for first iteration
            for fact in facts {
                if !transitive_preds.contains(&fact.predicate.as_str()) {
                    continue;
                }
                let a = &fact.subject;
                let pred = &fact.predicate;
                if let Some(b_list) = obj_map.get(a.as_str()) {
                    for b in b_list {
                        if let Some(c_list) = obj_map.get(*b) {
                            for c in c_list {
                                if a.as_str() != *c {
                                    let t = Triple::new(a.as_str(), pred.as_str(), *c);
                                    if !facts.contains(&t) {
                                        inferred.push(t);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else {
            // Incremental: only extend from new facts
            // Build lookup indexes from full facts (only transitive predicates)
            let mut obj_map: std::collections::HashMap<&str, Vec<&str>> =
                std::collections::HashMap::new();
            let mut subj_map: std::collections::HashMap<&str, Vec<&str>> =
                std::collections::HashMap::new();
            for fact in facts.iter() {
                if transitive_preds.contains(&fact.predicate.as_str()) {
                    obj_map
                        .entry(fact.subject.as_str())
                        .or_default()
                        .push(fact.object.as_str());
                    subj_map
                        .entry(fact.object.as_str())
                        .or_default()
                        .push(fact.subject.as_str());
                }
            }

            for fact in new_facts {
                if !transitive_preds.contains(&fact.predicate.as_str()) {
                    continue;
                }
                let pred = &fact.predicate;
                let a = &fact.subject;
                let b = &fact.object;

                // Forward: (a, b) + (b, c) -> (a, c)
                if let Some(c_list) = obj_map.get(b.as_str()) {
                    for c in c_list {
                        if a.as_str() != *c {
                            let t = Triple::new(a.as_str(), pred.as_str(), *c);
                            if !facts.contains(&t) {
                                inferred.push(t);
                            }
                        }
                    }
                }
                // Backward: (z, a) + (a, b) -> (z, b)
                if let Some(z_list) = subj_map.get(a.as_str()) {
                    for z in z_list {
                        if *z != b.as_str() {
                            let t = Triple::new(*z, pred.as_str(), b.as_str());
                            if !facts.contains(&t) {
                                inferred.push(t);
                            }
                        }
                    }
                }
            }
        }
        inferred
    }
}

/// Prp-symp: Symmetric property inference.
///
/// If `x P y` and `P` is symmetric, then `y P x`.
pub struct PrpSymp;

impl Rule for PrpSymp {
    fn id(&self) -> RuleId {
        RuleId::PrpSymp
    }

    fn apply(
        &self,
        ontology: &Ontology,
        facts: &HashSet<Triple>,
        new_facts: &[Triple],
    ) -> Vec<Triple> {
        let mut inferred = Vec::new();
        let source: Vec<&Triple> = if new_facts.is_empty() {
            facts.iter().collect()
        } else {
            new_facts
                .iter()
                .filter(|t| t.predicate != "rdf:type")
                .collect()
        };
        for fact in source {
            if fact.predicate == "rdf:type" {
                continue;
            }
            if let Some(prop_def) = ontology.properties.get(&fact.predicate) {
                if prop_def.is_symmetric {
                    let t = Triple::new(&fact.object, &fact.predicate, &fact.subject);
                    if !facts.contains(&t) {
                        inferred.push(t);
                    }
                }
            }
        }
        inferred
    }
}

/// State machine reachability via Transition closure.
///
/// Scans facts for `from_state` / `to_state` pairs (Transition instances),
/// builds a state adjacency graph, then computes the transitive closure.
/// Output: `(A, "reachable", B)` for every reachable pair A ≠ B.
///
/// Well-formedness: a Transition carries exactly one `from_state` and one
/// `to_state`. A subject carrying several values is **ambiguous**, so the edge
/// is not invented — it is skipped and the subject is flagged with
/// `(subject, "ambiguous_transition", reason)`. Previously the last value in
/// `HashSet` iteration order silently won, which made the closure
/// irreproducible across runs on identical input.
///
/// Determinism: values are collected in `BTreeSet`s and neighbours are walked
/// in sorted order, so both the emitted set and its order are a pure function
/// of `facts`.
pub struct StateReach;

impl Rule for StateReach {
    fn id(&self) -> RuleId {
        RuleId::StateReach
    }

    fn apply(
        &self,
        _ontology: &Ontology,
        facts: &HashSet<Triple>,
        _new_facts: &[Triple],
    ) -> Vec<Triple> {
        // 1. Collect every value per subject so multi-valued facts stay visible
        //    instead of silently overwriting each other.
        let mut from_map: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut to_map: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for fact in facts {
            match fact.predicate.as_str() {
                "from_state" => {
                    from_map
                        .entry(fact.subject.as_str())
                        .or_default()
                        .insert(fact.object.as_str());
                }
                "to_state" => {
                    to_map
                        .entry(fact.subject.as_str())
                        .or_default()
                        .insert(fact.object.as_str());
                }
                _ => {}
            }
        }

        // 2. Build adjacency from well-formed transitions only; flag the rest.
        let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut inferred: Vec<Triple> = Vec::new();
        for (subj, froms) in &from_map {
            let Some(tos) = to_map.get(subj) else {
                continue;
            };
            if froms.len() > 1 || tos.len() > 1 {
                let reason = if froms.len() > 1 && tos.len() > 1 {
                    "multiple_from_state_and_to_state"
                } else if froms.len() > 1 {
                    "multiple_from_state"
                } else {
                    "multiple_to_state"
                };
                let t = Triple::new(*subj, "ambiguous_transition", reason);
                if !facts.contains(&t) {
                    inferred.push(t);
                }
                continue;
            }
            let from = *froms.iter().next().expect("froms checked non-empty");
            let to = *tos.iter().next().expect("tos checked non-empty");
            adj.entry(from).or_default().insert(to);
        }

        if adj.is_empty() {
            return inferred;
        }

        // 3. Transitive closure via DFS from each node (no self-loops).
        let nodes: Vec<&str> = adj.keys().copied().collect();
        for &start in &nodes {
            let mut visited: BTreeSet<&str> = BTreeSet::new();
            let mut queue: Vec<&str> = vec![start];
            while let Some(curr) = queue.pop() {
                if let Some(neighbors) = adj.get(curr) {
                    for &next in neighbors {
                        if visited.insert(next) {
                            queue.push(next);
                            if next != start {
                                let t = Triple::new(start, "reachable", next);
                                if !facts.contains(&t) {
                                    inferred.push(t);
                                }
                            }
                        }
                    }
                }
            }
        }
        inferred
    }
}

/// Returns the default set of OWL-lite inference rules.
pub fn default_rules() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(CaxSco),
        Box::new(CaxEqc),
        Box::new(PrpSpo),
        Box::new(PrpEqp),
        Box::new(PrpInv),
        Box::new(PrpTrp),
        Box::new(PrpSymp),
        Box::new(StateReach),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Class, DataType, Ontology, Property};

    fn make_ontology() -> Ontology {
        let mut onto = Ontology::new("test");

        onto.add_class(Class::new("Thing"));
        onto.add_class(Class::new("Person").with_superclass("Thing"));
        onto.add_class(Class::new("Employee").with_superclass("Person"));
        onto.add_class(Class::new("Manager").with_superclass("Employee"));
        onto.add_class(Class::new("Worker").with_equivalent_class("Employee"));
        onto.classes
            .get_mut("Employee")
            .unwrap()
            .equivalent_classes
            .push("Worker".to_string());

        onto.add_property(Property::new("name", "Person", DataType::String));
        onto.add_property(
            Property::new("reportsTo", "Employee", DataType::String).with_inverse_of("manages"),
        );
        onto.add_property(
            Property::new("manages", "Manager", DataType::String).with_inverse_of("reportsTo"),
        );
        onto.add_property(Property::new("ancestor", "Person", DataType::String).transitive());
        onto.add_property(Property::new("friendOf", "Person", DataType::String).symmetric());
        onto.add_property(
            Property::new("worksUnder", "Employee", DataType::String)
                .with_subproperty_of("reportsTo"),
        );

        onto
    }

    #[test]
    fn test_cax_sco_basic() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::type_of("alice", "Employee")]
            .into_iter()
            .collect();

        let rule = CaxSco;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::type_of("alice", "Person")));
        assert!(inferred.contains(&Triple::type_of("alice", "Thing")));
    }

    #[test]
    fn test_cax_sco_manager() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::type_of("bob", "Manager")]
            .into_iter()
            .collect();

        let rule = CaxSco;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::type_of("bob", "Employee")));
        assert!(inferred.contains(&Triple::type_of("bob", "Person")));
        assert!(inferred.contains(&Triple::type_of("bob", "Thing")));
    }

    #[test]
    fn test_cax_eqc() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::type_of("alice", "Employee")]
            .into_iter()
            .collect();

        let rule = CaxEqc;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::type_of("alice", "Worker")));
    }

    #[test]
    fn test_prp_inv() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::new("alice", "reportsTo", "bob")]
            .into_iter()
            .collect();

        let rule = PrpInv;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new("bob", "manages", "alice")));
    }

    #[test]
    fn test_prp_trp() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![
            Triple::new("alice", "ancestor", "bob"),
            Triple::new("bob", "ancestor", "charlie"),
        ]
        .into_iter()
        .collect();

        let rule = PrpTrp;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new("alice", "ancestor", "charlie")));
    }

    #[test]
    fn test_prp_trp_no_short_self_loop() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::new("alice", "ancestor", "bob")]
            .into_iter()
            .collect();

        let rule = PrpTrp;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(!inferred.contains(&Triple::new("alice", "ancestor", "alice")));
    }

    #[test]
    fn test_prp_symp() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::new("alice", "friendOf", "bob")]
            .into_iter()
            .collect();

        let rule = PrpSymp;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new("bob", "friendOf", "alice")));
    }

    #[test]
    fn test_prp_spo() {
        let onto = make_ontology();
        let facts: HashSet<Triple> = vec![Triple::new("alice", "worksUnder", "bob")]
            .into_iter()
            .collect();

        let rule = PrpSpo;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new("alice", "reportsTo", "bob")));
    }

    #[test]
    fn test_prp_eqp() {
        let mut onto = make_ontology();
        onto.add_property(
            Property::new("email", "Person", DataType::String)
                .with_equivalent_property("emailAddress"),
        );

        let facts: HashSet<Triple> = vec![Triple::new("alice", "email", "a@b.com")]
            .into_iter()
            .collect();

        let rule = PrpEqp;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new("alice", "emailAddress", "a@b.com")));
    }

    #[test]
    fn test_state_reach_direct() {
        let onto = Ontology::new("test");
        let facts: HashSet<Triple> = vec![
            Triple::new("tr1", "from_state", "State::A"),
            Triple::new("tr1", "to_state", "State::B"),
        ]
        .into_iter()
        .collect();
        let rule = StateReach;
        let inferred = rule.apply(&onto, &facts, &[]);
        assert!(inferred.contains(&Triple::new("State::A", "reachable", "State::B")));
        assert_eq!(inferred.len(), 1); // no self-loop
    }

    #[test]
    fn test_state_reach_transitive() {
        let onto = Ontology::new("test");
        let facts: HashSet<Triple> = vec![
            Triple::new("tr1", "from_state", "State::A"),
            Triple::new("tr1", "to_state", "State::B"),
            Triple::new("tr2", "from_state", "State::B"),
            Triple::new("tr2", "to_state", "State::C"),
        ]
        .into_iter()
        .collect();
        let rule = StateReach;
        let inferred = rule.apply(&onto, &facts, &[]);
        assert!(inferred.contains(&Triple::new("State::A", "reachable", "State::B")));
        assert!(inferred.contains(&Triple::new("State::B", "reachable", "State::C")));
        assert!(inferred.contains(&Triple::new("State::A", "reachable", "State::C")));
        assert_eq!(inferred.len(), 3);
    }

    #[test]
    fn test_state_reach_no_self_loop() {
        let onto = Ontology::new("test");
        // A -> B -> A (cycle)
        let facts: HashSet<Triple> = vec![
            Triple::new("tr1", "from_state", "State::A"),
            Triple::new("tr1", "to_state", "State::B"),
            Triple::new("tr2", "from_state", "State::B"),
            Triple::new("tr2", "to_state", "State::A"),
        ]
        .into_iter()
        .collect();
        let rule = StateReach;
        let inferred = rule.apply(&onto, &facts, &[]);
        assert!(inferred.contains(&Triple::new("State::A", "reachable", "State::B")));
        assert!(inferred.contains(&Triple::new("State::B", "reachable", "State::A")));
        // No self-loops: (A, reachable, A) and (B, reachable, B) must not appear
        assert!(!inferred.contains(&Triple::new("State::A", "reachable", "State::A")));
        assert!(!inferred.contains(&Triple::new("State::B", "reachable", "State::B")));
        assert_eq!(inferred.len(), 2);
    }

    #[test]
    fn test_state_reach_empty() {
        let onto = Ontology::new("test");
        let facts: HashSet<Triple> = HashSet::new();
        let rule = StateReach;
        let inferred = rule.apply(&onto, &facts, &[]);
        assert!(inferred.is_empty());
    }

    #[test]
    fn test_state_reach_multi_from_is_ambiguous_not_guessed() {
        let onto = Ontology::new("test");
        // tr1 claims two source states: no edge may be invented from it.
        let facts: HashSet<Triple> = vec![
            Triple::new("tr1", "from_state", "State::A"),
            Triple::new("tr1", "from_state", "State::Z"),
            Triple::new("tr1", "to_state", "State::B"),
            Triple::new("tr2", "from_state", "State::B"),
            Triple::new("tr2", "to_state", "State::C"),
        ]
        .into_iter()
        .collect();
        let rule = StateReach;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new(
            "tr1",
            "ambiguous_transition",
            "multiple_from_state"
        )));
        // tr1 contributes no edge at all...
        assert!(!inferred.contains(&Triple::new("State::A", "reachable", "State::B")));
        assert!(!inferred.contains(&Triple::new("State::Z", "reachable", "State::B")));
        // ...while the well-formed tr2 still closes normally.
        assert!(inferred.contains(&Triple::new("State::B", "reachable", "State::C")));
        assert_eq!(inferred.len(), 2);
    }

    #[test]
    fn test_state_reach_multi_to_is_ambiguous_not_guessed() {
        let onto = Ontology::new("test");
        let facts: HashSet<Triple> = vec![
            Triple::new("tr1", "from_state", "State::A"),
            Triple::new("tr1", "to_state", "State::B"),
            Triple::new("tr1", "to_state", "State::Y"),
        ]
        .into_iter()
        .collect();
        let rule = StateReach;
        let inferred = rule.apply(&onto, &facts, &[]);

        assert!(inferred.contains(&Triple::new(
            "tr1",
            "ambiguous_transition",
            "multiple_to_state"
        )));
        assert!(!inferred.contains(&Triple::new("State::A", "reachable", "State::B")));
        assert!(!inferred.contains(&Triple::new("State::A", "reachable", "State::Y")));
        assert_eq!(inferred.len(), 1);
    }

    #[test]
    fn test_state_reach_is_deterministic_across_insertion_orders() {
        // The same fact set built in two different insertion orders must yield
        // the identical inference vector (order included), since HashMap
        // iteration order may differ between the two sets.
        let triples = vec![
            Triple::new("tr1", "from_state", "State::A"),
            Triple::new("tr1", "to_state", "State::B"),
            Triple::new("tr2", "from_state", "State::B"),
            Triple::new("tr2", "to_state", "State::C"),
            Triple::new("tr3", "from_state", "State::C"),
            Triple::new("tr3", "to_state", "State::D"),
            Triple::new("tr4", "from_state", "State::A"),
            Triple::new("tr4", "to_state", "State::D"),
        ];
        let forward: HashSet<Triple> = triples.iter().cloned().collect();
        let mut reversed = triples.clone();
        reversed.reverse();
        let backward: HashSet<Triple> = reversed.into_iter().collect();

        let rule = StateReach;
        let a = rule.apply(&Ontology::new("test"), &forward, &[]);
        let b = rule.apply(&Ontology::new("test"), &backward, &[]);
        assert_eq!(a, b, "inference must not depend on HashSet iteration order");
        assert_eq!(a.len(), 6); // 4 direct + 2 transitive (A->C, B->D)... plus A->D already direct
    }

    #[test]
    fn test_default_rules_returns_all() {
        let rules = default_rules();
        assert_eq!(rules.len(), 8);
        let ids: HashSet<RuleId> = rules.iter().map(|r| r.id()).collect();
        assert!(ids.contains(&RuleId::CaxSco));
        assert!(ids.contains(&RuleId::CaxEqc));
        assert!(ids.contains(&RuleId::PrpSpo));
        assert!(ids.contains(&RuleId::PrpEqp));
        assert!(ids.contains(&RuleId::PrpInv));
        assert!(ids.contains(&RuleId::PrpTrp));
        assert!(ids.contains(&RuleId::PrpSymp));
        assert!(ids.contains(&RuleId::StateReach));
    }
}

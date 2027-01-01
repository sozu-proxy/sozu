//! What can be taken away from a statement of a policy and leave Datalog.

use sozu_connector_contract::biscuit::Statement;

/// The statement removed, then each branch of its `or`, then each term of each branch. A term that
/// binds a variable used elsewhere cannot go: what is left is not Datalog, and is skipped.
pub fn mutations(statement: &Statement) -> Vec<(String, Option<Statement>)> {
    let id = &statement.id;
    let mut mutations = vec![(format!("without {id}"), None)];
    let Some(kind) = ["check if ", "reject if ", "allow if "]
        .iter()
        .find(|kind| statement.source.starts_with(**kind))
    else {
        return mutations;
    };
    let branches: Vec<Vec<&str>> = (statement.source[kind.len()..].split(" or "))
        .map(terms)
        .collect();
    let with = |branches: &[Vec<&str>]| {
        let branches: Vec<_> = branches.iter().map(|branch| branch.join(", ")).collect();
        let source = format!("{kind}{}", branches.join(" or "));
        Statement::parse(id, &statement.file, &source).ok()
    };
    assert!(with(&branches).is_some(), "{id}: the split lost something");
    for (b, branch) in branches.iter().enumerate() {
        if branches.len() > 1 {
            let mut kept = branches.clone();
            kept.remove(b);
            let mutated = with(&kept).expect("a branch stands alone");
            mutations.push((format!("{id} without its branch {}", b + 1), Some(mutated)));
        }
        for (t, term) in branch.iter().enumerate().filter(|_| branch.len() > 1) {
            let mut kept = branches.clone();
            kept[b].remove(t);
            let mutated = with(&kept);
            mutations.extend(mutated.map(|m| (format!("{id} without `{term}`"), Some(m))));
        }
    }
    mutations
}

/// The predicates and expressions of a body: what the commas outside parentheses separate.
fn terms(branch: &str) -> Vec<&str> {
    let (mut terms, mut depth, mut start) = (Vec::new(), 0, 0);
    for (index, c) in branch.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                terms.push(branch[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    terms.push(branch[start..].trim());
    terms
}

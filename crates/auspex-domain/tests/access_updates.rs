//! Ordinary updates and real lockouts as real NixOS modules evaluate them, and which of them
//! ask for the typed name (AUS-22). `nix/auspex/access-options.nix` writes the fixture and
//! fails when it is out of date.

use auspex_domain::access::{AccessConfig, Login, compare, parse_config};
use serde_json::Value;

fn side(base: &Value, changes: &Value) -> AccessConfig {
    let mut all = base.as_object().unwrap().clone();
    all.extend(changes.as_object().unwrap().clone());
    parse_config(&Value::Object(all).to_string()).unwrap()
}

#[test]
fn an_ordinary_update_asks_for_no_name_and_a_real_lockout_does() {
    let file: Value = serde_json::from_str(include_str!("fixtures/access-updates.json")).unwrap();
    let login = Login {
        user: "root",
        port: 22,
    };
    let rows = file["rows"].as_array().unwrap();
    let mut wrong = Vec::new();
    for row in rows {
        let old = side(&file["base"], &row["before"]);
        let new = side(&file["base"], &row["after"]);
        let d = compare(&old, &new, login);
        let lockout = row["lockout"].as_bool().unwrap();
        // A row that should differ and does not tests nothing.
        let alike = row["alike"].as_bool().unwrap();
        if (row["before"] == row["after"]) != alike {
            wrong.push(format!("{}: alike is {}", row["name"], !alike));
        }
        if d.lockouts.is_empty() == lockout || !d.unreadable.is_empty() {
            wrong.push(format!(
                "{}: lockouts {:?}, unreadable {:?}",
                row["name"], d.lockouts, d.unreadable
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let ordinary = rows.iter().filter(|r| r["lockout"] == false).count();
    assert!(ordinary >= 6, "{ordinary}");
}

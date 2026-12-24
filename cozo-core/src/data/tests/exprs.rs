/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use itertools::Itertools;

use crate::data::expr::{compute_bounds, Expr};
use crate::data::functions::{OP_GE, OP_GT, OP_LE, OP_LT};
use crate::data::symb::Symbol;
use crate::data::tuple::TupleT;
use crate::parse::SourceSpan;
use crate::runtime::relation::RelationId;
use crate::{DataValue, DbInstance, ScriptMutability};

#[test]
fn expression_eval() {
    let db = DbInstance::default();

    let res = db
        .run_default(
            r#"
    ?[a] := a = if(2 + 3 > 1 * 99999, 190291021 + 14341234212 / 2121)
    "#,
        )
        .unwrap();
    assert_eq!(res.rows[0][0], DataValue::Null);

    let res = db
        .run_default(
            r#"
    ?[a] := a = if(2 + 3 > 1, true, false)
    "#,
        )
        .unwrap();
    assert!(res.rows[0][0].get_bool().unwrap());
}

/// Numbers that are equal to a filter but not to the storage, and their neighbours.
fn numbers() -> Vec<DataValue> {
    const EXACT: i64 = 1 << 53;
    let mut ints = vec![0, 1, i64::MAX, i64::MAX - 1, i64::MIN, i64::MIN + 1];
    for near in [EXACT, 1 << 60] {
        for i in near - 2..=near + 2 {
            ints.extend([i, -i]);
        }
    }
    let mut floats = vec![
        0.0,
        f64::from_bits(1),
        0.5,
        1.5,
        1e300,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ];
    floats.extend(ints.iter().map(|i| *i as f64));
    floats.extend(floats.clone().iter().map(|f| -f));
    let ints = ints.into_iter().map(DataValue::from);
    ints.chain(floats.into_iter().map(DataValue::from))
        .collect()
}

#[test]
fn bounds_contain_every_number_that_passes_the_filter() {
    let column = Symbol::new("a", SourceSpan::default());
    let key = |val: &DataValue| [val.clone()].encode_as_key(RelationId(1));
    let mut passed = 0;
    for op in [&OP_GE, &OP_GT, &OP_LE, &OP_LT] {
        for constant in numbers() {
            for column_first in [true, false] {
                let mut args = vec![
                    Expr::Binding {
                        var: column.clone(),
                        tuple_pos: None,
                    },
                    Expr::Const {
                        val: constant.clone(),
                        span: SourceSpan::default(),
                    },
                ];
                if !column_first {
                    args.reverse();
                }
                let filter = Expr::Apply {
                    op,
                    args: args.into(),
                    span: SourceSpan::default(),
                };
                let (lower, upper) =
                    compute_bounds(&[filter], std::slice::from_ref(&column)).unwrap();
                for val in numbers() {
                    let mut args = [val.clone(), constant.clone()];
                    if !column_first {
                        args.reverse();
                    }
                    if (op.inner)(&args).unwrap() != DataValue::from(true) {
                        continue;
                    }
                    passed += 1;
                    let case = format!("{} {args:?}: {lower:?} to {upper:?}", op.name);
                    assert!(lower[0] <= val && val <= upper[0], "{case}");
                    assert!(key(&lower[0]) <= key(&val), "{case}");
                    assert!(key(&val) <= key(&upper[0]), "{case}");
                }
            }
        }
    }
    assert!(passed > 10_000);
}

#[test]
fn filters_on_key_columns_find_every_number() {
    let tmp = tempfile::tempdir().unwrap();
    let sqlite = tmp.path().join("numbers.sqlite");
    for db in [
        DbInstance::default(),
        DbInstance::new("sqlite", sqlite, "").unwrap(),
    ] {
        let run = |script: &str, params: &[(&str, DataValue)]| {
            let params = params.iter().map(|(k, v)| (k.to_string(), v.clone()));
            db.run_script(script, params.collect(), ScriptMutability::Mutable)
                .unwrap_or_else(|e| panic!("{script}: {e:?}"))
        };
        let rows = numbers().into_iter().enumerate();
        let rows = rows.map(|(id, val)| DataValue::list(vec![DataValue::from(id as i64), val]));
        let rows = [("rows", DataValue::list(rows.collect_vec()))];
        run("?[id, a] <- $rows :create plain {id => a}", &rows);
        run("?[id, a] <- $rows :create first {a, id}", &rows);
        run(
            "r[id, a] <- $rows ?[g, a, id] := r[id, a], g in ['x', 'y'] :create second {g, a, id}",
            &rows,
        );
        run(
            "r[id, a] <- $rows ?[a, id, at] := r[id, a], at = [1, true]
             :create timed {a, id, at: Validity}",
            &rows,
        );
        // A null in front of the numbers must stay outside of a range that starts with a number,
        // because comparing it with one is an error.
        run("?[a, id] <- [[null, -1]] :put first {a, id}", &[]);

        for constant in [
            DataValue::from(0),
            DataValue::from(0.0),
            DataValue::from(-0.0),
            DataValue::from(0.5),
            DataValue::from(1i64 << 60),
            DataValue::from((1i64 << 60) as f64),
            DataValue::from(i64::MIN),
            DataValue::from(-1e300),
            DataValue::from(1e300),
            DataValue::from(f64::NAN),
        ] {
            for (filter, from_below) in [
                ("a >= $c", true),
                ("a > $c", true),
                ("$c <= a", true),
                ("$c < a", true),
                ("a <= $c", false),
                ("a < $c", false),
                ("$c >= a", false),
                ("$c > a", false),
            ] {
                let ids = |body: &str| {
                    let res = run(
                        &format!("{body}, {filter} :order id"),
                        &[("c", constant.clone())],
                    );
                    res.rows.into_iter().map(|r| r[0].clone()).collect_vec()
                };
                // The column is not in the key here, so nothing but the filter decides.
                let expected = ids("?[id] := *plain{id, a}");
                let mut bodies = vec![
                    "g[g] <- [['x'], ['y']] ?[id] := g[g], *second{g, a, id}",
                    "?[id] := *timed{a, id @ 2}",
                    "r[a, id] := *plain{id, a} ?[id] := r[a, id]",
                ];
                if from_below {
                    bodies.push("?[id] := *first{a, id}");
                }
                for body in bodies {
                    assert_eq!(ids(body), expected, "{body}, {filter}, {constant:?}");
                }
            }
        }

        // Two bounds that meet at zero: `0` once and `-0.0` twice.
        let zeros = run(
            "?[count(id)] := *first{a, id}, a >= $from, a <= $to",
            &[("from", DataValue::from(0)), ("to", DataValue::from(-0.0))],
        );
        assert_eq!(zeros.rows[0][0], DataValue::from(3));
    }
}

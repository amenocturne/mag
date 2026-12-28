use mag::profile::{CompileProfiler, OperationCounters};
use mag::{CompileRequest, CompilerLimits, CompilerOptions};
use serde_json::{json, Value};
use std::path::Path;

fn check(source: &str, expected: Value) -> OperationCounters {
    let run = |memoized_calls| {
        let profiler = CompileProfiler::new();
        let limits = CompilerLimits {
            memoized_calls,
            ..CompilerLimits::default()
        };
        let result = mag::compile(
            CompileRequest {
                source,
                source_dir: Path::new("."),
                inputs: json!({}),
                module_roots: &[Path::new(env!("CARGO_MANIFEST_DIR")).join("lib")],
                options: CompilerOptions { limits },
            },
            Some(&profiler),
        )
        .unwrap();
        assert_eq!(result, expected, "memoized_calls={memoized_calls}");
        profiler.snapshot().counters
    };
    assert_eq!(run(0).memoized_call_hits, 0);
    run(1);
    run(CompilerLimits::default().memoized_calls)
}

#[test]
fn each_cache_hit_rebuilds_local_records_once_across_all_paths() {
    let counters = check(
        r#"
type Leaf {n: Int}
type Branch {left: Leaf, right: Leaf}
type Choice = Some(Branch) | None
type Tree {branch: Branch, leaves: List<Leaf>, choice: Choice}
let leaf: fn(Int) -> Leaf = |n| => Leaf {n: n}
let tree: fn(Int) -> Tree = |n| => {
  let left = leaf(n)
  let branch = Branch {left: left, right: leaf(n)}
  Tree {branch: branch, leaves: [left], choice: Choice.Some(branch)}
}
let seed = leaf(1)
let a = tree(1)
let b = tree(1)
let c = tree(1)
artifact {
  fresh: [same_origin(seed, a.branch.left), same_origin(a, b), same_origin(b.branch, c.branch),
          same_origin(a.branch.left, b.branch.left), same_origin(b.branch.right, c.branch.right)],
  separate: same_origin(b.branch.left, b.branch.right),
  list_alias: same_origin(first(b.leaves), b.branch.left),
  sum_alias: match b.choice {case Some(x) => same_origin(x, b.branch), case None => false},
}
"#,
        json!({
            "fresh": [false, false, false, false, false],
            "separate": false, "list_alias": true, "sum_alias": true,
        }),
    );
    // Both calls inside tree hit the seeded leaf. The next two calls hit tree.
    assert_eq!(counters.memoized_call_hits, 4);
    let bodies: u64 = counters.user_function_executions_by_name.values().sum();
    assert_eq!(bodies, 2);
}

#[test]
fn tuple_set_and_map_entries_still_refer_to_the_same_leaf() {
    check(
        r#"
import core.map as dict
import core.set as set
type Leaf {n: Int}
type Holder {leaf: Leaf, index: Map<Leaf, Leaf>, keys: Set<Leaf>, both: (Leaf, Leaf)}
let build: fn(Int) -> Holder = |n| => {
  let leaf = Leaf {n: n}
  Holder {
    leaf: leaf,
    index: dict.insert(dict.empty<Leaf, Leaf>(), leaf, leaf),
    keys: set.insert(set.empty<Leaf>(), leaf),
    both: (leaf, leaf),
  }
}
let a = build(1)
let b = build(1)
let index = dict.insert(dict.empty<Leaf, Leaf>(), b.leaf, b.leaf)
artifact {
  lookup: same_origin(b.leaf, dict.get(b.index, b.leaf)),
  key: same_origin(b, assoc(b, "index", index)),
  set_alias: same_origin(b, assoc(b, "keys", set.insert(set.empty<Leaf>(), b.leaf))),
  tuple_alias: same_origin(b, assoc(b, "both", (b.leaf, b.leaf))),
  changed: [same_origin(b, assoc(b, "index", a.index)), same_origin(b, assoc(b, "keys", a.keys)),
            same_origin(b, assoc(b, "both", a.both))],
}
"#,
        json!({
            "lookup": true, "key": true, "set_alias": true, "tuple_alias": true,
            "changed": [false, false, false],
        }),
    );
}

#[test]
fn first_use_of_a_forward_binding_does_not_make_it_local_to_the_call() {
    check(
        r#"
type Item {n: Int}
type Pair {input: Item, captured: Item}
let wrap: fn(Item) -> Pair = |item| => Pair {input: item, captured: later}
let make: fn(Int) -> Item = |n| => Item {n: n}
let x = make(1)
let y = make(1)
let a = wrap(x)
let b = wrap(x)
let replay = wrap(x)
let later = make(1)
let c = wrap(y)
let same: fn(Item, Item) -> Bool = |p, q| => same_origin(p, q)
let keep: fn(Item) -> Item = |item| => assoc(item, "n", item.n)
artifact {
  reversed: [same(x, x), same(x, y), same(y, x), same(y, y)],
  unchanged: [same_origin(keep(x), x), same_origin(keep(y), y)],
  captures: [same(a.captured, later), same(b.captured, later), same(replay.captured, later)],
  inputs: [same(b.input, x), same(c.input, y), same(b.input, c.input)],
}
"#,
        json!({
            "captures": [true, true, true], "inputs": [true, true, false],
            "reversed": [true, false, false, true],
            "unchanged": [true, true],
        }),
    );
}

#[test]
fn fresh_and_captured_packed_fields_can_coexist_in_the_same_result() {
    let counters = check(
        r#"
type Packet {fresh: PackedValue, alias: PackedValue, borrowed: PackedValue}
let shared = pack(1)
let packet: fn(Int) -> Packet = |n| => {
  let local = pack(n)
  Packet {fresh: local, alias: local, borrowed: shared}
}
let a = packet(1)
let b = packet(1)
artifact {
  alias: same_origin(b, assoc(b, "fresh", b.alias)),
  fresh: same_origin(b, assoc(b, "fresh", a.fresh)),
  borrowed: same_origin(b, assoc(b, "borrowed", shared)),
}
"#,
        json!({"alias": true, "fresh": false, "borrowed": true}),
    );
    assert_eq!(counters.memoized_call_hits, 1);
}

#[test]
fn repeated_updates_keep_the_unchanged_path_and_refresh_the_changed_path() {
    check(
        r#"
type Setting {enabled: Bool}
type Pair {left: Setting, right: Setting}
let edit: fn(Pair, Bool) -> Pair = |p, flag| =>
  assoc(p, "left", assoc(p.left, "enabled", flag))
let off = Setting {enabled: false}
let pair = Pair {left: off, right: off}
let a = edit(pair, true)
let b = edit(pair, true)
artifact {
  noop: [same_origin(pair, edit(pair, false)), same_origin(pair, edit(pair, false))],
  changed: [b.left.enabled, same_origin(a, b), same_origin(a.left, b.left)],
  untouched: same_origin(b.right, off),
}
"#,
        json!({"noop": [true, true], "changed": [true, false, false], "untouched": true}),
    );
}

//! Select by mask (FR-SEL-03, Num +) over a 100k-entry listing -- the M1
//! exit demo's "select 100k files by mask".
//!
//! Measures exactly what the panel runs on Enter in the Select group
//! dialog: `DirectoryModel::set_selected_where` with a
//! `duet_search::NameMask` predicate over every visible entry, plus the
//! `clear_selection` that resets it between iterations. In-memory only,
//! like `entry_store.rs`: the listing is already loaded when the user
//! presses Num +, so filesystem cost is not part of this path.

use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use duet_bench::corpus::{self, CorpusScale};
use duet_index::{DirectoryModel, SortColumn};
use duet_search::NameMask;
use duet_types::EntryKind;

const SEED: u64 = 0xD0E7_B3A5_C0DE_5EED;

/// The masks measured: the match-all fast path, one prefix glob, and a
/// several-masks-with-exclusion pattern (one compiled regex each side).
const MASKS: [(&str, &str); 3] = [
    ("match_all", "*.*"),
    ("prefix", "f*"),
    ("multi_exclude", "*_1* *_2*;*_3* | *_12* *_23*"),
];

fn bench_select_by_mask(c: &mut Criterion) {
    let plan = corpus::plan(CorpusScale::HundredK, SEED);
    let mut model = DirectoryModel::new();
    for e in &plan.entries {
        model.entries_mut().push(&e.name, &e.metadata);
    }
    model.sort_by(SortColumn::Name, true);

    let mut group = c.benchmark_group("select_by_mask_100k");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(5));
    group.throughput(Throughput::Elements(model.order().len() as u64));
    for (label, text) in MASKS {
        let mask = NameMask::parse(text, false).expect("bench masks compile");
        group.bench_with_input(BenchmarkId::from_parameter(label), &mask, |b, mask| {
            b.iter(|| {
                model.clear_selection();
                let changed = model.set_selected_where(true, |entries, id| {
                    entries.kind(id) != EntryKind::Directory
                        && mask.matches(entries.name(id).as_bytes())
                });
                std::hint::black_box(changed)
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_select_by_mask);
criterion_main!(benches);

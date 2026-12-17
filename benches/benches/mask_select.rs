//! Select by mask (FR-SEL-03, Num +) over 100k- and 1M-entry listings --
//! the M1 exit demo's "select 100k files by mask", and the largest listing
//! NFR-06 sizes the panel for.
//!
//! Measures the three steps `duet_ui::file_table::FileTable::apply_mask`
//! runs, separately, because they run on different threads:
//!
//! - `snapshot` -- `DirectoryModel::visible_names`, on the UI thread;
//! - `match/<mask>` -- `VisibleNames::matching_ids` with a
//!   `duet_search::NameMask` (exact-name parse, as the dialog uses), on
//!   the core runtime;
//! - `apply` -- `DirectoryModel::set_selected_ids` with every id (the
//!   worst case, `*.*`), back on the UI thread, after `clear_selection`.
//!
//! In-memory only, like `entry_store.rs`: the listing is already loaded
//! when the user presses Num +.

use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use duet_bench::corpus::{self, CorpusScale};
use duet_index::{DirectoryModel, SortColumn};
use duet_search::NameMask;

const SEED: u64 = 0xD0E7_B3A5_C0DE_5EED;

/// The masks measured: the match-all fast path, one prefix glob, and a
/// several-masks-with-exclusion pattern (one compiled regex each side).
const MASKS: [(&str, &str); 3] = [
    ("match_all", "*.*"),
    ("prefix", "f*"),
    ("multi_exclude", "*_1* *_2*;*_3* | *_12* *_23*"),
];

fn bench_select_by_mask(c: &mut Criterion) {
    for scale in [CorpusScale::HundredK, CorpusScale::OneM] {
        let plan = corpus::plan(scale, SEED);
        let mut model = DirectoryModel::new();
        for e in &plan.entries {
            model.entries_mut().push(&e.name, &e.metadata);
        }
        model.sort_by(SortColumn::Name, true);
        let snapshot = model.visible_names();

        let mut group = c.benchmark_group(format!("select_by_mask_{}", scale.label()));
        group.sample_size(10);
        group.measurement_time(Duration::from_secs(5));
        group.throughput(Throughput::Elements(snapshot.len() as u64));

        group.bench_function("snapshot", |b| {
            b.iter(|| std::hint::black_box(model.visible_names()));
        });
        for (label, text) in MASKS {
            let mask = NameMask::parse_exact(text, false).expect("bench masks compile");
            group.bench_with_input(BenchmarkId::new("match", label), &mask, |b, mask| {
                b.iter(|| {
                    std::hint::black_box(
                        snapshot.matching_ids(|name, is_dir| !is_dir && mask.matches(name)),
                    )
                });
            });
        }
        let all = snapshot.matching_ids(|_, is_dir| !is_dir);
        group.bench_function("apply", |b| {
            b.iter(|| {
                model.clear_selection();
                std::hint::black_box(model.set_selected_ids(true, &all))
            });
        });
        group.finish();
    }
}

criterion_group!(benches, bench_select_by_mask);
criterion_main!(benches);

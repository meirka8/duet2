//! Sorting a loaded listing (FR-NAV-06, T-3.2.2's "1M-entry sort ≤ 400 ms")
//! over the 100k- and 1M-entry corpora: what a header click, a sort key
//! (Ctrl+F3..F7) or a `settings.toml` sort-setting change costs. Each
//! iteration is one `DirectoryModel::set_sort_options`, i.e. key
//! generation (collation keys for names, on the Rayon pool) plus the
//! comparison sort plus re-deriving the filtered order -- the whole
//! re-sort, as the UI thread runs it today.
//!
//! The model is pre-sorted by size between iterations of the name cases
//! (and by name for the size case), so no iteration sorts an
//! already-sorted order.

use std::time::{Duration, Instant};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use duet_bench::corpus::{self, CorpusScale};
use duet_index::{DirectoryModel, SortColumn, SortOptions};

const SEED: u64 = 0xD0E7_B3A5_C0DE_5EED;

fn bench_sort(c: &mut Criterion) {
    let cases: [(&str, SortOptions); 4] = [
        ("name_natural", SortOptions::default()),
        (
            "name_plain",
            SortOptions {
                natural: false,
                ..SortOptions::default()
            },
        ),
        (
            "name_case_sensitive",
            SortOptions {
                case_sensitive: true,
                ..SortOptions::default()
            },
        ),
        (
            "size_desc",
            SortOptions {
                column: SortColumn::Size,
                ascending: false,
                ..SortOptions::default()
            },
        ),
    ];
    for scale in [CorpusScale::HundredK, CorpusScale::OneM] {
        let plan = corpus::plan(scale, SEED);
        let mut model = DirectoryModel::new();
        for e in &plan.entries {
            model.entries_mut().push(&e.name, &e.metadata);
        }

        let mut group = c.benchmark_group(format!("sort_{}", scale.label()));
        group.sample_size(10);
        group.measurement_time(Duration::from_secs(8));
        group.throughput(Throughput::Elements(plan.entries.len() as u64));
        for (label, options) in cases {
            let other = if options.column == SortColumn::Size {
                SortColumn::Name
            } else {
                SortColumn::Size
            };
            group.bench_function(label, |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        model.sort_by(other, true);
                        let start = Instant::now();
                        model.set_sort_options(options);
                        total += start.elapsed();
                    }
                    total
                });
            });
        }
        group.finish();
    }
}

criterion_group!(benches, bench_sort);
criterion_main!(benches);

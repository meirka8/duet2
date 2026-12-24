// SPDX-License-Identifier: MIT
//! Test support: which [`crate::FileSystem`] methods a backend that only
//! forwards leaves to the trait's provided body.
//!
//! A provided method answers for a backend in general, not for the one
//! behind the wrapper: `pending_writeback_upper_bound` once fell back that
//! way to a figure that leaves out FUSE writeback pages, and
//! `open_regular`'s provided body can block on a FIFO.

/// The names of the `fn`s declared at the top level of the block that
/// follows `header` in `source` (4-space indent, as rustfmt writes).
fn methods_after(source: &str, header: &str) -> Vec<String> {
    let start = source.find(header).expect("header present");
    let body = &source[start..];
    let end = body.find("\n}\n").expect("block closes");
    body[..end]
        .lines()
        .filter_map(|line| {
            let rest = line
                .strip_prefix("    async fn ")
                .or_else(|| line.strip_prefix("    fn "))?;
            Some(rest.split(['(', '<']).next()?.trim().to_string())
        })
        .collect()
}

/// Asserts that the `impl` block after `header` in `source` has every
/// `FileSystem` method but exactly those in `left`, each listed with the
/// reason its provided body is right there.
pub(crate) fn assert_all_but(source: &str, header: &str, left: &[(&str, &str)]) {
    let of_trait = methods_after(include_str!("fs.rs"), "pub trait FileSystem");
    let of_impl = methods_after(source, header);
    assert!(of_trait.len() > 20, "parsed the trait: {of_trait:?}");
    // The counts match too: a method the parser cannot see (`unsafe fn`, an
    // attribute on the same line) still fails here.
    assert_eq!(
        of_trait.len(),
        of_impl.len() + left.len(),
        "trait {of_trait:?} vs {header} {of_impl:?}"
    );
    let missing: Vec<_> = of_trait.iter().filter(|m| !of_impl.contains(m)).collect();
    let left: Vec<_> = left.iter().map(|(m, _)| *m).collect();
    assert_eq!(missing, left, "left to the trait by {header}");
}

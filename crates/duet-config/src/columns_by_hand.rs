// SPDX-License-Identifier: MIT
//! Writing a list of columns into a file its user writes too.
//!
//! A list is one value of `settings.toml`, and Duet knows the one it read at
//! the start. What was done to the file since (another width, a comment)
//! would be gone with the first drag of a column. So only what Duet changed
//! itself is written into the list that is in the file.

use toml_edit::{Array, InlineTable, Value};

/// The columns of `list` with their keys; `None` if it isn't such a list.
fn columns(list: &Value) -> Option<Vec<(&str, &InlineTable)>> {
    list.as_array()?
        .iter()
        .map(|column| {
            let column = column.as_inline_table()?;
            Some((column.get("key")?.as_str()?, column))
        })
        .collect()
}

fn width(column: &InlineTable) -> Option<f64> {
    let width = column.get("width")?;
    width
        .as_float()
        .or_else(|| width.as_integer().map(|whole| whole as f64))
}

/// `now` as it is to be written where the file has `there`: the columns are
/// those of `now`, but a width that is as Duet knew it (`was`) is left as the
/// file has it, and so is the order if Duet didn't change it. What Duet has
/// no notion of stays: other columns, other keys, comments. Any other value
/// than a list of columns is written as it is.
pub(crate) fn merged(was: Option<&Value>, now: &Value, there: &Value) -> Value {
    let (Some(new), Some(old), Some(list)) = (columns(now), columns(there), there.as_array())
    else {
        return now.clone();
    };
    let was = was.and_then(columns);
    let find = |columns: &[(&str, &InlineTable)], key: &str| {
        columns.iter().position(|(other, _)| *other == key)
    };
    let known = |key: &str| was.as_ref().and_then(|was| Some(was[find(was, key)?].1));

    let same_columns = was
        .as_ref()
        .is_some_and(|was| was.iter().map(|c| c.0).eq(new.iter().map(|c| c.0)));
    // The columns to write, by their places in the file's list (`Ok`) or in
    // the new one, and those of the file that are no longer wanted.
    let (mut order, mut gone) = (Vec::new(), Vec::new());
    if same_columns {
        order.extend((0..old.len()).map(Ok));
    } else {
        for (ix, (key, _)) in new.iter().enumerate() {
            order.push(find(&old, key).ok_or(ix));
        }
        for (ix, (key, _)) in old.iter().enumerate() {
            if order.contains(&Ok(ix)) {
                continue;
            }
            // Without `was`, Duet's own are not told from the others.
            let hidden = known(key).is_some() || find(&new, key).is_some();
            if hidden || was.is_none() {
                gone.push(ix);
            } else {
                order.push(Ok(ix));
            }
        }
    }

    let mut written: Array = list.clone();
    written.clear();
    let indent = old
        .iter()
        .filter_map(|(_, column)| column.decor().prefix()?.as_str())
        .find_map(|before| Some(before[before.rfind('\n')?..].to_string()));
    for from in order {
        let mut column = match from {
            Ok(ix) => old[ix].1.clone(),
            Err(ix) => {
                let mut column = new[ix].1.clone();
                let before = indent.clone().unwrap_or_else(|| {
                    let first = written.is_empty();
                    (if first { "" } else { " " }).to_string()
                });
                column.decor_mut().set_prefix(before);
                column
            }
        };
        let key = match from {
            Ok(ix) => old[ix].0,
            Err(ix) => new[ix].0,
        };
        // (Of two columns with one key the first is the one shown.)
        let shown = from.is_err() || from == Ok(find(&old, key).unwrap_or_default());
        if shown && let Some(new) = find(&new, key).and_then(|ix| width(new[ix].1)) {
            let changed = known(key).is_none_or(|was| width(was) != Some(new));
            if changed && width(&column) != Some(new) {
                let mut value = Value::from(new);
                match column.get_mut("width") {
                    Some(there) => {
                        *value.decor_mut() = there.decor().clone();
                        *there = value;
                    }
                    None => {
                        column.insert("width", value);
                    }
                }
            }
        }
        written.push_formatted(Value::InlineTable(column));
    }
    // The comments beside a column that is gone aren't.
    let mut left = String::new();
    for ix in gone {
        let decor = old[ix].1.decor();
        for part in [decor.prefix(), decor.suffix()] {
            if let Some(part) = part.and_then(|part| part.as_str())
                && part.contains('#')
            {
                left.push_str(part);
            }
        }
    }
    if !left.is_empty() {
        let after = written.trailing().as_str().unwrap_or_default().to_string();
        written.set_trailing(format!("{left}{after}"));
    }
    Value::Array(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(text: &str) -> Value {
        let doc: toml_edit::DocumentMut = format!("c = {text}\n").parse().unwrap();
        doc["c"].as_value().unwrap().clone()
    }

    fn written(was: Option<&str>, now: &str, there: &str) -> String {
        let was = was.map(list);
        let text = merged(was.as_ref(), &list(now), &list(there)).to_string();
        // Still what TOML reads.
        list(&text);
        text.trim().to_string()
    }

    const WAS: &str =
        r#"[{key = "name"}, {key = "size", width = 90.0}, {key = "date", width = 130.0}]"#;

    #[test]
    fn a_dragged_width_leaves_the_rest_of_the_list_alone() {
        let wider =
            r#"[{key = "name"}, {key = "size", width = 120.0}, {key = "date", width = 130.0}]"#;
        let mine = r#"[
    # mine
    { key = "name" },
    { key = "date", width = 200 }, # long dates
    { key = "camera", lens = true },
    { key = "size", width = 90 },
    # the end
]"#;
        assert_eq!(
            written(Some(WAS), wider, mine),
            mine.replace("width = 90 ", "width = 120.0 ")
        );
        // Nothing of it changed by Duet: nothing written.
        assert_eq!(written(Some(WAS), WAS, mine), mine);
    }

    #[test]
    fn a_hidden_column_leaves_its_comments_and_a_shown_one_lines_up() {
        let now = r#"[{key = "name"}, {key = "ext", width = 70.0}, {key = "date", width = 130.0}]"#;
        let mine = r#"[
    { key = "name" },
    # not too wide
    { key = "size", width = 90 },
    { key = "date", width = 200 },
]"#;
        let text = written(Some(WAS), now, mine);
        assert!(text.contains("# not too wide"), "{text}");
        assert!(!text.contains("size"), "{text}");
        assert!(text.contains(r#"{ key = "date", width = 200 }"#), "{text}");
        assert!(text.contains("\n    {key = \"ext\""), "{text}");
        let places = ["name", "ext", "date"].map(|key| text.find(key).unwrap());
        assert!(places.is_sorted(), "{text}");
    }

    #[test]
    fn without_a_list_to_compare_with_the_new_one_is_written() {
        let now = r#"[{key = "name"}, {key = "size", width = 120.0}]"#;
        let text = written(None, now, WAS);
        assert!(text.contains("120.0") && !text.contains("date"), "{text}");
        assert_eq!(written(None, "0.5", "0.4"), "0.5");
        assert_eq!(written(None, now, "[1, 2]"), now);
    }
}

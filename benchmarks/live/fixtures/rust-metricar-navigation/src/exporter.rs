//! Text exposition with a STABLE two-level ordering contract (README):
//! level 1 sort by `metric_name`; level 2 sort by `label_value` within
//! each level-1 group. Both orderings are parser-facing promises.

pub fn export(series: &[(String, String, usize)]) -> String {
    let mut ordered: Vec<(String, String, usize)> = series.to_vec();
    // Level 1 then level 2 in one stable comparison: by metric_name,
    // then by label_value within the same level-1 group.
    ordered.sort_by(
        |(name_a, value_a, _), (name_b, value_b, _)| {
            name_a.cmp(name_b).then_with(|| value_a.cmp(value_b))
        },
    );
    let mut lines: Vec<String> = Vec::with_capacity(ordered.len());
    for (name, push, count) in ordered {
        lines.push(format!("metric={name} series={push} count={count}"));
    }
    lines.join("\n")
}

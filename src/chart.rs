//! Cost per day under the daily table: one column per calendar day, stacked
//! by agent, so the shape of a whole history fits in a few lines.

use std::collections::BTreeMap;

use crate::agg::Group;
use crate::model::Agent;
use crate::time::{civil_from_days, Day};
use crate::util::{cost, Paint};

const ROWS: usize = 8;
const EIGHTHS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The chart for `cols` terminal columns, or None when nothing would show.
pub fn daily(groups: &[&Group], cols: usize, paint: &Paint) -> Option<String> {
    let mut days: BTreeMap<i64, [f64; 3]> = BTreeMap::new();
    for g in groups {
        let day = Day::parse(&g.period)
            .expect("daily periods are dates")
            .number();
        let agent = Agent::ALL.iter().position(|&a| a == g.agent).unwrap();
        days.entry(day).or_default()[agent] += g.cost;
    }
    render(&days, cols, paint)
}

/// `days` maps days since the epoch to cost per agent, in `Agent::ALL` order.
fn render(days: &BTreeMap<i64, [f64; 3]>, cols: usize, paint: &Paint) -> Option<String> {
    let total = |d: i64| days.get(&d).map_or(0.0, |c| c.iter().sum::<f64>());
    let (&first, _) = days.first_key_value()?;
    let (&last, _) = days.last_key_value()?;
    // The axis label is widest for the largest cost, which may be cut off.
    let gutter = cost(days.keys().map(|&d| total(d)).fold(0.0, f64::max)).len();
    let room = cols.checked_sub(gutter + 2).filter(|&r| r >= 7)?;
    let shown = ((last - first + 1) as usize).min(room);
    let start = last + 1 - shown as i64;
    // Few days get wider bars with a gap between them.
    let slot = (room / shown).clamp(1, 3);
    let bar = if slot == 1 { 1 } else { slot - 1 };
    let max = (start..=last).map(total).fold(0.0, f64::max);
    if max <= 0.0 {
        return None;
    }

    let columns: Vec<[usize; 4]> = (start..=last)
        .map(|d| {
            stack(
                days.get(&d).copied().unwrap_or_default(),
                max,
                paint.is_on(),
            )
        })
        .collect();
    let mut lines = Vec::with_capacity(ROWS + 2);
    for row in (0..ROWS).rev() {
        let mut line = if row == ROWS - 1 {
            format!("{:>gutter$} ┤", cost(max))
        } else {
            format!("{:gutter$} │", "")
        };
        for b in &columns {
            let glyph = match cell(b, row) {
                None => " ".to_string(),
                Some((eighths, lower, None)) => {
                    paint.agent(Agent::ALL[lower], &EIGHTHS[eighths].to_string())
                }
                Some((eighths, lower, Some(upper))) => paint.agent_on(
                    Agent::ALL[lower],
                    Agent::ALL[upper],
                    &EIGHTHS[eighths].to_string(),
                ),
            };
            line.push_str(&glyph.repeat(bar));
            line.push_str(&" ".repeat(slot - bar));
        }
        lines.push(line.trim_end().to_string());
    }
    lines.push(format!("{:gutter$} └{}", "", "─".repeat(shown * slot)));

    // The first day, then each month where it starts; a month crowding out the
    // first day wins.
    let mut marks: Vec<(usize, String)> = (start..=last)
        .enumerate()
        .filter_map(|(i, d)| {
            let (_, m, day) = civil_from_days(d);
            let month = MONTHS[m as usize - 1];
            match (i, day) {
                (0, 1) => Some((0, month.to_string())),
                (0, _) => Some((0, format!("{month} {day}"))),
                (_, 1) => Some((i * slot, month.to_string())),
                _ => None,
            }
        })
        .collect();
    if marks.len() > 1 && marks[1].0 <= marks[0].1.len() {
        marks.remove(0);
    }
    let mut labels = String::new();
    for (at, text) in marks {
        let used = labels.chars().count();
        if labels.is_empty() || at > used {
            labels.push_str(&" ".repeat(at - used));
            labels.push_str(&text);
        }
    }
    lines.push(paint.dim(&format!("{:gutter$}  {labels}", "")));
    Some(lines.join("\n"))
}

/// Top of each agent's segment in eighths of a cell, bottom first. A day with
/// any cost shows at least one eighth, in its main agent's colour. Without
/// colour the agents are one bar.
fn stack(costs: [f64; 3], max: f64, colour: bool) -> [usize; 4] {
    let scale = |c: f64| (c / max * (ROWS * 8) as f64).round() as usize;
    let mut b = [0; 4];
    let mut sum = 0.0;
    for i in 0..3 {
        sum += costs[i];
        b[i + 1] = scale(sum);
    }
    if sum > 0.0 && b[3] == 0 {
        let main = (0..3)
            .max_by(|&i, &j| costs[i].total_cmp(&costs[j]))
            .unwrap();
        b[main + 1..].fill(1);
    }
    if colour {
        b
    } else {
        [0, b[3], b[3], b[3]]
    }
}

/// Row `row` of a column: eighths filled from the bottom, their agent, and
/// the agent filling the rest of the cell. Heights are exact; colours are
/// not: a full cell shows the agents at its bottom and top, and the top cell
/// of a bar shows the agent with most of it.
fn cell(b: &[usize; 4], row: usize) -> Option<(usize, usize, Option<usize>)> {
    let (lo, hi) = (row * 8, row * 8 + 8);
    if b[3] <= lo {
        return None;
    }
    let share = |i: usize| b[i + 1].min(hi).saturating_sub(b[i].max(lo));
    if b[3] < hi {
        let most = (0..3).rev().max_by_key(|&i| share(i)).unwrap();
        return Some((b[3] - lo, most, None));
    }
    let lower = (0..3).find(|&i| b[i + 1] > lo).unwrap();
    let upper = (0..3).find(|&i| b[i + 1] >= hi).unwrap();
    if lower == upper {
        return Some((8, lower, None));
    }
    Some((b[lower + 1] - lo, lower, Some(upper)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cell_shows_its_lower_agent_and_the_one_above() {
        // Claude to 1.5 cells, Codex to 2.25, Antigravity to 3.5.
        let b = [0, 12, 18, 28];
        assert_eq!(cell(&b, 0), Some((8, 0, None)));
        assert_eq!(cell(&b, 1), Some((4, 0, Some(1))));
        assert_eq!(cell(&b, 2), Some((2, 1, Some(2))));
        // The top cell keeps the bar's height, in its main agent's colour.
        assert_eq!(cell(&b, 3), Some((4, 2, None)));
        assert_eq!(cell(&b, 4), None);
        assert_eq!(cell(&[0, 1, 3, 5], 0), Some((5, 1, None)));
        // Antigravity's sliver inside the cell loses to Codex above it.
        assert_eq!(cell(&[0, 2, 3, 20], 0), Some((2, 0, Some(2))));
    }

    #[test]
    fn a_tiny_day_shows_in_its_own_agents_colour() {
        // $1 against a $750 day rounds to nothing, but still shows an eighth.
        assert_eq!(stack([1.0, 0.0, 0.0], 750.0, true), [0, 1, 1, 1]);
        assert_eq!(stack([0.0, 1.0, 0.5], 750.0, true), [0, 0, 1, 1]);
        assert_eq!(stack([0.0, 0.0, 0.0], 750.0, true), [0, 0, 0, 0]);
    }

    #[test]
    fn days_without_usage_leave_gaps() {
        // Jan 28 and Feb 1, 1970; nothing in between.
        let days = BTreeMap::from([(27, [4.0, 0.0, 0.0]), (31, [0.0, 1.0, 1.0])]);
        let chart = render(&days, 40, &Paint::new(false)).unwrap();
        let expected = "\
$4.00 ┤██
      │██
      │██
      │██
      │██          ██
      │██          ██
      │██          ██
      │██          ██
      └───────────────
       Jan 28      Feb";
        assert_eq!(chart, expected);
    }
}

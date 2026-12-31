//! A table of figures: a row for each figure, a column for each case.

/// The table, filled row by row.
pub struct Table {
    heads: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    /// An empty table with a column for each of `cases`.
    pub fn new(cases: impl IntoIterator<Item = String>) -> Self {
        let mut heads = vec!["figure".to_owned()];
        heads.extend(cases);
        Self {
            heads,
            rows: Vec::new(),
        }
    }

    /// Adds a row: the figure's name, then its value for each case.
    pub fn row(&mut self, name: &str, cells: impl IntoIterator<Item = String>) {
        let mut row = vec![name.to_owned()];
        row.extend(cells);
        self.rows.push(row);
    }

    /// Prints it with aligned columns, in the form Markdown takes.
    pub fn print(&self) {
        let all = || std::iter::once(&self.heads).chain(&self.rows);
        let widths: Vec<usize> = (0..self.heads.len())
            .map(|c| {
                let cells = all().filter_map(|row| row.get(c));
                cells.map(|s| s.chars().count()).max().unwrap_or(0).max(3)
            })
            .collect();
        let line = |row: &[String]| {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .enumerate()
                .map(|(c, (cell, &w))| {
                    if c == 0 {
                        format!("{cell:<w$}")
                    } else {
                        format!("{cell:>w$}")
                    }
                })
                .collect();
            println!("| {} |", cells.join(" | "));
        };
        line(&self.heads);
        let rule: Vec<String> = widths
            .iter()
            .enumerate()
            .map(|(c, &w)| {
                if c == 0 {
                    "-".repeat(w)
                } else {
                    format!("{}:", "-".repeat(w - 1))
                }
            })
            .collect();
        line(&rule);
        for row in &self.rows {
            line(row);
        }
    }

    /// Prints it as comma-separated values. A comma inside a cell becomes a semicolon.
    pub fn print_csv(&self) {
        for row in std::iter::once(&self.heads).chain(&self.rows) {
            let cells: Vec<String> = row.iter().map(|c| c.replace(',', ";")).collect();
            println!("{}", cells.join(","));
        }
    }
}

/// A figure with so many decimals, or `none`.
pub fn figure(value: impl Into<Option<f64>>, decimals: usize) -> String {
    match value.into() {
        Some(x) => format!("{x:.decimals$}"),
        None => "none".to_owned(),
    }
}

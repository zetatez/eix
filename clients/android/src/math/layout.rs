//! A small TeX subset laid out on a character grid.
//!
//! Not a TeX engine and not an image rasterizer: it honours the commands agent
//! replies actually use — fractions, roots, scripts, big operators, grown
//! delimiters, `\text{…}` and the common symbol table — and draws every glyph in
//! a monospace cell grid. The handheld paints that grid with the system
//! monospace font, so there is no font dependency, no subprocess, and nothing
//! per-frame beyond copying characters.
//!
//! Anything the parser does not understand is emitted as the source text it came
//! from, so a half-supported formula stays readable instead of blank.

/// One laid-out box: rows of glyph cells plus the baseline row index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Boxes {
    pub rows: Vec<Vec<char>>,
    /// Row the surrounding line aligns with.
    pub baseline: usize,
}

impl Boxes {
    pub fn width(&self) -> usize {
        self.rows.iter().map(Vec::len).max().unwrap_or(0)
    }

    pub fn height(&self) -> usize {
        self.rows.len()
    }

    /// Rendered text, trailing spaces trimmed per row.
    pub fn to_lines(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect()
    }
}

/// Input longer than this is not prose worth drawing; it falls back to source.
pub const MAX_SOURCE_CHARS: usize = 2_000;
/// Widest laid-out row; wider is truncated with a marker.
pub const MAX_COLS: usize = 160;
/// Tallest laid-out block: a runaway `\frac` chain must not push the transcript
/// off screen.
pub const MAX_ROWS: usize = 48;

/// Lay out `source` on a grid. `None` means "not renderable, show source".
pub fn layout(source: &str) -> Option<Boxes> {
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_SOURCE_CHARS {
        return None;
    }
    let nodes = Parser::new(trimmed).parse();
    let mut boxed = render(&Node::Seq(nodes));
    if boxed.rows.len() > MAX_ROWS {
        boxed.rows.truncate(MAX_ROWS);
        boxed.baseline = boxed.baseline.min(boxed.rows.len().saturating_sub(1));
    }
    if boxed.width() > MAX_COLS {
        for row in &mut boxed.rows {
            row.truncate(MAX_COLS);
            if let Some(last) = row.last_mut() {
                *last = '…';
            }
        }
    }
    Some(boxed)
}

// ---------------------------------------------------------------------------
// Parsing

#[derive(Clone, Debug, PartialEq)]
enum Node {
    /// A sequence, already in reading order.
    Seq(Vec<Node>),
    Text(String),
    Frac(Box<Node>, Box<Node>),
    Sqrt(Option<Box<Node>>, Box<Node>),
    Scripts {
        base: Box<Node>,
        sup: Option<Box<Node>>,
        sub: Option<Box<Node>>,
    },
    BigOp {
        glyph: char,
        limits: bool,
        sup: Option<Box<Node>>,
        sub: Option<Box<Node>>,
    },
    Delimited {
        left: char,
        right: char,
        body: Box<Node>,
    },
}

struct Parser {
    chars: Vec<char>,
    at: usize,
}

impl Parser {
    fn new(source: &str) -> Self {
        Self {
            chars: source.chars().collect(),
            at: 0,
        }
    }

    fn parse(mut self) -> Vec<Node> {
        self.sequence(None)
    }

    /// Parse until `stop` (a closer) or end of input.
    fn sequence(&mut self, stop: Option<char>) -> Vec<Node> {
        let mut nodes = Vec::new();
        while let Some(c) = self.peek() {
            if Some(c) == stop {
                self.at += 1;
                break;
            }
            if c == '}' {
                // Stray closer: literal, so nothing is lost.
                self.at += 1;
                nodes.push(Node::Text("}".into()));
                continue;
            }
            nodes.push(self.atom());
        }
        nodes
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    /// One atom with any following `^`/`_` scripts attached.
    fn atom(&mut self) -> Node {
        let base = self.base();
        let mut sup = None;
        let mut sub = None;
        loop {
            match self.peek() {
                Some('^') => {
                    self.at += 1;
                    sup = Some(Box::new(self.base()));
                }
                Some('_') => {
                    self.at += 1;
                    sub = Some(Box::new(self.base()));
                }
                _ => break,
            }
        }
        if let Node::BigOp { glyph, limits, .. } = base {
            return Node::BigOp {
                glyph,
                limits,
                sup,
                sub,
            };
        }
        if sup.is_none() && sub.is_none() {
            return base;
        }
        Node::Scripts {
            base: Box::new(base),
            sup,
            sub,
        }
    }

    fn base(&mut self) -> Node {
        match self.bump() {
            None => Node::Text(String::new()),
            Some('{') => Node::Seq(self.sequence(Some('}'))),
            Some('\\') => self.command(),
            Some(c) if c.is_whitespace() => Node::Text(" ".into()),
            Some(c) => Node::Text(c.to_string()),
        }
    }

    fn command(&mut self) -> Node {
        let name = self.read_name();
        if name.is_empty() {
            // A lone backslash is shown as written.
            return Node::Text("\\".into());
        }
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                Node::Frac(Box::new(self.argument()), Box::new(self.argument()))
            }
            "sqrt" => {
                let index = if self.peek() == Some('[') {
                    Some(Box::new(self.bracket()))
                } else {
                    None
                };
                Node::Sqrt(index, Box::new(self.argument()))
            }
            "text" | "mathrm" | "mathbf" | "mathit" => Node::Text(self.raw_group()),
            "left" => {
                let left = self.delimiter();
                let mut body = Vec::new();
                while self.at < self.chars.len() {
                    if self.peek() == Some('\\') && self.word_after_backslash() == "right" {
                        self.at += 1;
                        let _ = self.read_name();
                        let right = self.delimiter();
                        return Node::Delimited {
                            left,
                            right,
                            body: Box::new(Node::Seq(body)),
                        };
                    }
                    body.push(self.atom());
                }
                Node::Delimited {
                    left,
                    right: ' ',
                    body: Box::new(Node::Seq(body)),
                }
            }
            other => {
                if let Some((glyph, limits)) = big_operator(other) {
                    return Node::BigOp {
                        glyph,
                        limits,
                        sup: None,
                        sub: None,
                    };
                }
                if let Some(glyph) = symbol(other) {
                    return Node::Text(glyph.to_string());
                }
                if let Some(space) = named_space(other) {
                    return Node::Text(space.to_string());
                }
                // Unknown command: keep the source so the reader still sees
                // what was written.
                Node::Text(format!("\\{other}"))
            }
        }
    }

    fn read_name(&mut self) -> String {
        let mut name = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphabetic() {
                name.push(c);
                self.at += 1;
            } else {
                break;
            }
        }
        name
    }

    fn word_after_backslash(&self) -> String {
        let mut word = String::new();
        let mut i = self.at + 1;
        while i < self.chars.len() && self.chars[i].is_ascii_alphabetic() {
            word.push(self.chars[i]);
            i += 1;
        }
        word
    }

    /// One argument: a `{…}` group, a command, or a single character.
    fn argument(&mut self) -> Node {
        while self.peek() == Some(' ') {
            self.at += 1;
        }
        self.base()
    }

    fn bracket(&mut self) -> Node {
        let mut nodes = Vec::new();
        if self.bump() != Some('[') {
            return Node::Text("[".into());
        }
        while let Some(c) = self.peek() {
            if c == ']' {
                self.at += 1;
                break;
            }
            nodes.push(self.atom());
        }
        Node::Seq(nodes)
    }

    /// Text argument taken verbatim, for `\text{…}`.
    fn raw_group(&mut self) -> String {
        while self.peek() == Some(' ') {
            self.at += 1;
        }
        if self.peek() != Some('{') {
            return self.bump().map(String::from).unwrap_or_default();
        }
        self.at += 1;
        let mut text = String::new();
        let mut depth = 1;
        while let Some(c) = self.bump() {
            match c {
                '{' => {
                    depth += 1;
                    text.push(c);
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    text.push(c);
                }
                _ => text.push(c),
            }
        }
        text
    }

    fn delimiter(&mut self) -> char {
        while self.peek() == Some(' ') {
            self.at += 1;
        }
        match self.bump() {
            Some('\\') => {
                let name = self.read_name();
                match name.as_str() {
                    "{" => '{',
                    "}" => '}',
                    "|" => '‖',
                    "langle" => '⟨',
                    "rangle" => '⟩',
                    other => symbol(other)
                        .and_then(|glyph| glyph.chars().next())
                        .unwrap_or(' '),
                }
            }
            Some('{') => '{',
            Some('}') => '}',
            Some(c) => c,
            None => ' ',
        }
    }
}

fn big_operator(name: &str) -> Option<(char, bool)> {
    Some(match name {
        "sum" => ('∑', true),
        "prod" => ('∏', true),
        "int" => ('∫', false),
        "iint" => ('∬', false),
        "oint" => ('∮', false),
        "lim" => ('L', true),
        "max" => ('M', true),
        "min" => ('m', true),
        _ => return None,
    })
}

fn named_space(name: &str) -> Option<&'static str> {
    Some(match name {
        "quad" | "qquad" => " ",
        "," | ";" | ":" => " ",
        "!" => "",
        _ => return None,
    })
}

/// Symbols agent replies use most; every glyph is in the Android system fonts.
pub fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "pi" => "π",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "Delta" => "Δ",
        "epsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "Theta" => "Θ",
        "kappa" => "κ",
        "lambda" => "λ",
        "Lambda" => "Λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "rho" => "ρ",
        "sigma" => "σ",
        "Sigma" => "Σ",
        "tau" => "τ",
        "phi" => "φ",
        "Phi" => "Φ",
        "chi" => "χ",
        "psi" => "ψ",
        "Psi" => "Ψ",
        "omega" => "ω",
        "Omega" => "Ω",
        "infty" => "∞",
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "cdots" => "⋯",
        "ldots" => "…",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "propto" => "∝",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "supset" => "⊃",
        "cup" => "∪",
        "cap" => "∩",
        "emptyset" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "neg" => "¬",
        "land" => "∧",
        "lor" => "∨",
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "leftrightarrow" => "↔",
        "mapsto" => "↦",
        "partial" => "∂",
        "nabla" => "∇",
        "degree" => "°",
        "prime" => "′",
        "therefore" => "∴",
        "because" => "∵",
        "angle" => "∠",
        "perp" => "⊥",
        "parallel" => "∥",
        "odot" => "⊙",
        "otimes" => "⊗",
        "oplus" => "⊕",
        "bullet" => "•",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Composition

/// Width of one character in cells. CJK and full-width forms take two, which is
/// what a monospace Android font paints for them.
pub fn char_width(c: char) -> usize {
    let code = c as u32;
    let wide = matches!(
        code,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFD
    );
    if wide {
        2
    } else {
        1
    }
}

fn text_box(text: &str) -> Boxes {
    let mut row: Vec<char> = Vec::new();
    for c in text.chars() {
        row.push(c);
        if char_width(c) == 2 {
            row.push(' ');
        }
    }
    if row.is_empty() {
        row.push(' ');
    }
    Boxes {
        rows: vec![row],
        baseline: 0,
    }
}

fn render(node: &Node) -> Boxes {
    match node {
        Node::Seq(nodes) => {
            let mut parts = nodes.iter().map(render);
            let Some(first) = parts.next() else {
                return text_box(" ");
            };
            parts.fold(first, hcat)
        }
        Node::Text(text) => text_box(text),
        Node::Frac(num, den) => fraction(&render(num), &render(den)),
        Node::Sqrt(index, body) => root(index.as_deref().map(render), render(body)),
        Node::Scripts { base, sup, sub } => scripts(
            render(base),
            sup.as_deref().map(render),
            sub.as_deref().map(render),
            false,
        ),
        Node::BigOp {
            glyph,
            limits,
            sup,
            sub,
        } => scripts(
            text_box(&glyph.to_string()),
            sup.as_deref().map(render),
            sub.as_deref().map(render),
            *limits,
        ),
        Node::Delimited { left, right, body } => delimited(*left, *right, render(body)),
    }
}

/// Place `right` beside `left`, aligning both on one baseline.
fn hcat(left: Boxes, right: Boxes) -> Boxes {
    let above = left.baseline.max(right.baseline);
    let below_left = left.rows.len() - 1 - left.baseline;
    let below_right = right.rows.len() - 1 - right.baseline;
    let total = above + 1 + below_left.max(below_right);
    let mut rows = vec![Vec::new(); total];
    for (index, row) in left.rows.iter().enumerate() {
        rows[above - left.baseline + index].extend(row.iter().copied());
    }
    let left_width = left.width();
    let right_width = right.width();
    for (index, row) in right.rows.iter().enumerate() {
        let target = &mut rows[above - right.baseline + index];
        target.resize(left_width, ' ');
        target.extend(row.iter().copied());
    }
    for row in &mut rows {
        row.resize(left_width + right_width, ' ');
    }
    Boxes {
        rows,
        baseline: above,
    }
}

fn fraction(numerator: &Boxes, denominator: &Boxes) -> Boxes {
    let bar = numerator.width().max(denominator.width()).max(3);
    let mut rows: Vec<Vec<char>> = Vec::new();
    for row in &numerator.rows {
        rows.push(center(row, bar));
    }
    rows.push(vec!['─'; bar]);
    for row in &denominator.rows {
        rows.push(center(row, bar));
    }
    Boxes {
        baseline: numerator.rows.len(),
        rows,
    }
}

fn center(row: &[char], width: usize) -> Vec<char> {
    let slack = width.saturating_sub(row.len());
    let mut out = vec![' '; slack / 2];
    out.extend(row.iter().copied());
    out.resize(width, ' ');
    out
}

fn root(index: Option<Boxes>, body: Boxes) -> Boxes {
    let width = body.width();
    let mut rows: Vec<Vec<char>> = vec![{
        let mut row = vec![' '; 2];
        row.extend(std::iter::repeat('─').take(width));
        row
    }];
    for (position, row) in body.rows.iter().enumerate() {
        let lead = if position + 1 == body.rows.len() {
            '√'
        } else {
            '│'
        };
        let mut out = vec![lead, ' '];
        out.extend(row.iter().copied());
        rows.push(out);
    }
    let mut boxed = Boxes {
        baseline: 1 + body.baseline,
        rows,
    };
    if let Some(index) = index {
        // The index sits in the top-left corner, above the overline.
        let mut top = vec![' '; boxed.width().max(index.width())];
        for (position, c) in index.to_lines()[0].chars().enumerate().take(top.len()) {
            top[position] = c;
        }
        boxed.rows[0] = top;
        boxed.baseline += 1;
    }
    boxed
}

/// Attach scripts. `limits` stacks them above and below (big operators);
/// otherwise they sit to the right, raised and lowered.
fn scripts(base: Boxes, sup: Option<Boxes>, sub: Option<Boxes>, limits: bool) -> Boxes {
    if limits {
        let mut rows: Vec<Vec<char>> = Vec::new();
        let width = base.width();
        if let Some(sup) = &sup {
            rows.extend(sup.rows.iter().map(|row| center(row, width)));
        }
        let top = rows.len();
        rows.extend(base.rows.iter().cloned());
        if let Some(sub) = &sub {
            rows.extend(sub.rows.iter().map(|row| center(row, width)));
        }
        return Boxes {
            rows,
            baseline: top + base.baseline,
        };
    }
    let sup = sup.map(|boxed| pad(boxed, 1));
    let sub = sub.map(|boxed| pad(boxed, 1));
    let sup_rows = sup.as_ref().map_or(0, Boxes::height);
    let sub_rows = sub.as_ref().map_or(0, Boxes::height);
    let above = base.baseline + sup_rows;
    // A subscript needs its own row below the baseline even when the base is a
    // single row; otherwise `a_i` collapses onto the `a`.
    let below = (base.rows.len() - 1 - base.baseline).max(sub_rows);
    let total = above + 1 + below;
    let mut rows = vec![vec![' '; base.width()]; total];
    for (index, row) in base.rows.iter().enumerate() {
        rows[above - base.baseline + index] = row.clone();
    }
    let right = base.width();
    let mut width = right;
    if let Some(sup) = &sup {
        width = width.max(right + sup.width());
        for (index, row) in sup.rows.iter().enumerate() {
            let target = &mut rows[index];
            target.resize(right, ' ');
            target.extend(row.iter().copied());
        }
    }
    if let Some(sub) = &sub {
        width = width.max(right + sub.width());
        for (index, row) in sub.rows.iter().enumerate() {
            let slot = above + 1 + index;
            if slot < rows.len() {
                let target = &mut rows[slot];
                target.resize(right, ' ');
                target.extend(row.iter().copied());
            }
        }
    }
    for row in &mut rows {
        row.resize(width, ' ');
    }
    Boxes {
        rows,
        baseline: above,
    }
}

fn pad(mut boxed: Boxes, left: usize) -> Boxes {
    for row in &mut boxed.rows {
        let mut out = vec![' '; left];
        out.extend(row.iter().copied());
        *row = out;
    }
    boxed
}

/// Grow delimiters to the body height. Only shapes that tile are grown; every
/// other delimiter stays a single glyph.
fn delimited(left: char, right: char, body: Boxes) -> Boxes {
    let height = body.rows.len().max(1);
    let column = |c: char, closing: bool| -> Vec<char> {
        let (top, mid, bottom) = match (c, closing) {
            ('(', false) => ('⎛', '⎜', '⎝'),
            (')', true) => ('⎞', '⎟', '⎠'),
            ('[', false) => ('⎡', '⎢', '⎣'),
            (']', true) => ('⎤', '⎥', '⎦'),
            ('|', _) => ('│', '│', '│'),
            _ => return vec![c; 1],
        };
        if height <= 1 {
            return vec![c];
        }
        let mut out = vec![top];
        out.extend(std::iter::repeat(mid).take(height - 2));
        out.push(bottom);
        out
    };
    let left_column = column(left, false);
    let right_column = column(right, true);
    let mut rows = Vec::with_capacity(height);
    for index in 0..height {
        let mut row = vec![left_column.get(index).copied().unwrap_or(' ')];
        row.extend(
            body.rows
                .get(index)
                .map(|r| r.as_slice())
                .unwrap_or(&[] as &[char])
                .iter()
                .copied(),
        );
        row.push(right_column.get(index).copied().unwrap_or(' '));
        rows.push(row);
    }
    let width = 1 + body.width() + 1;
    for row in &mut rows {
        row.resize(width, ' ');
    }
    Boxes {
        rows,
        baseline: body.baseline,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(source: &str) -> Vec<String> {
        layout(source).expect("renderable").to_lines()
    }

    #[test]
    fn a_fraction_draws_a_real_bar_between_the_parts() {
        assert_eq!(
            lines(r"\frac{1}{2}"),
            vec![" 1".to_string(), "───".to_string(), " 2".to_string()]
        );
    }

    #[test]
    fn a_superscript_sits_above_the_baseline() {
        let boxed = layout("x^2").expect("renderable");
        let out = boxed.to_lines();
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[0].contains('2'), "{out:?}");
        assert!(out[1].starts_with('x'), "{out:?}");
        assert_eq!(boxed.baseline, 1, "surrounding prose aligns with the x row");
    }

    #[test]
    fn a_subscript_sits_below_the_baseline() {
        let boxed = layout("a_i").expect("renderable");
        let out = boxed.to_lines();
        assert_eq!(boxed.baseline, 0, "{out:?}");
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[1].contains('i'), "{out:?}");
    }

    #[test]
    fn a_sqrt_draws_the_radical_and_an_overline() {
        let out = lines(r"\sqrt{x+1}");
        assert_eq!(out, vec!["  ───".to_string(), "√ x+1".to_string()]);
    }

    #[test]
    fn an_indexed_root_puts_the_index_in_the_corner() {
        let out = lines(r"\sqrt[3]{x}");
        assert!(out[0].starts_with('3'), "{out:?}");
        assert!(out[1].contains('√'), "{out:?}");
    }

    #[test]
    fn integrals_and_sums_use_their_glyphs() {
        let integral = lines(r"\int_0^1 x dx");
        assert!(integral.iter().any(|row| row.contains('∫')), "{integral:?}");
        let sum = lines(r"\sum_{i=1}^{n} i");
        assert!(sum.iter().any(|row| row.contains('∑')), "{sum:?}");
        // Limits stack above and below, so `n` is on its own row.
        assert!(sum.iter().any(|row| row.trim() == "n"), "{sum:?}");
    }

    #[test]
    fn common_symbols_map_to_glyphs() {
        let joined = lines(r"\pi \le \infty \to \approx \times").join("");
        for glyph in ['π', '≤', '∞', '→', '≈', '×'] {
            assert!(joined.contains(glyph), "{glyph} missing from {joined:?}");
        }
    }

    #[test]
    fn text_mode_keeps_chinese_prose() {
        let joined = lines(r"\text{当 } x > 0").join("");
        assert!(joined.contains('当'), "{joined:?}");
        assert!(joined.contains('>'), "{joined:?}");
    }

    #[test]
    fn a_wide_cjk_glyph_takes_two_cells() {
        assert_eq!(char_width('当'), 2);
        assert_eq!(char_width('x'), 1);
        // One double-width glyph, a space and an ASCII letter take four cells,
        // so following text stays aligned with the monospace grid.
        let boxed = layout(r"\text{当 x}").expect("renderable");
        assert_eq!(boxed.width(), 4);
    }

    #[test]
    fn delimiters_grow_with_the_body() {
        let out = lines(r"\left(\frac{1}{2}\right)");
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out[0].starts_with('⎛'), "{out:?}");
        assert!(out[2].starts_with('⎝'), "{out:?}");
        assert!(out[1].ends_with('⎟'), "{out:?}");
    }

    #[test]
    fn an_unknown_command_survives_as_readable_source() {
        let joined = lines(r"\weirdcmd{x}").join("");
        assert!(joined.contains("\\weirdcmd"), "{joined:?}");
        assert!(joined.contains('x'), "{joined:?}");
    }

    #[test]
    fn an_unclosed_group_still_renders_its_content() {
        let joined = lines(r"\frac{1}{2").join("");
        assert!(joined.contains('1'), "{joined:?}");
        assert!(joined.contains('2'), "{joined:?}");
    }

    #[test]
    fn an_empty_source_is_not_renderable() {
        assert!(layout("   ").is_none());
    }

    #[test]
    fn an_oversized_source_is_refused_instead_of_slowing_the_frame() {
        let big = "x".repeat(MAX_SOURCE_CHARS + 1);
        assert!(layout(&big).is_none());
    }

    #[test]
    fn a_deep_fraction_chain_is_clamped_to_the_row_budget() {
        let mut source = "x".to_string();
        for _ in 0..60 {
            source = format!(r"\frac{{{source}}}{{y}}");
        }
        let boxed = layout(&source).expect("renderable");
        assert!(boxed.rows.len() <= MAX_ROWS, "{} rows", boxed.rows.len());
        assert!(!boxed.rows.is_empty());
    }

    #[test]
    fn a_very_wide_formula_is_truncated_with_a_marker() {
        let source = "x".repeat(400);
        // Over MAX_SOURCE_CHARS? No, 400 < 2000, so it lays out and then the
        // row is clipped.
        let boxed = layout(&source).expect("renderable");
        assert!(boxed.width() <= MAX_COLS, "{} cols", boxed.width());
        let last = boxed.to_lines().join("");
        assert!(last.ends_with('…'), "{last:?}");
    }

    #[test]
    fn plain_prose_renders_as_one_row() {
        let boxed = layout("hello world").expect("renderable");
        assert_eq!(boxed.to_lines(), vec!["hello world".to_string()]);
        assert_eq!(boxed.baseline, 0);
    }
}

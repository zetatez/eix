//! Built-in theme palettes.
//!
//! Kept apart from `config.rs` so the configuration logic stays readable; the
//! public path is still `eix_core::config::THEME_PRESETS` via a re-export.

/// A built-in `[theme] preset` palette. `None` slots mean "use the color the
/// consumer would use without any theme at all".
pub struct ThemePreset {
    pub name: &'static str,
    pub description: &'static str,
    pub background: Option<&'static str>,
    pub normal: Option<&'static str>,
    pub comment: Option<&'static str>,
    pub string: Option<&'static str>,
    pub function: Option<&'static str>,
    pub error: Option<&'static str>,
    pub diff_add: Option<&'static str>,
    pub diff_delete: Option<&'static str>,
    pub panel: Option<&'static str>,
    /// Faint alternate-row tint painted across the page. `None` leaves the
    /// background flat.
    pub stripe: Option<&'static str>,
}

impl ThemePreset {
    pub fn slot(&self, name: &str) -> Option<&'static str> {
        match name {
            "background" => self.background,
            "normal" => self.normal,
            "comment" => self.comment,
            "string" => self.string,
            "function" => self.function,
            "error" => self.error,
            "diff_add" => self.diff_add,
            "diff_delete" => self.diff_delete,
            "panel" => self.panel,
            "stripe" => self.stripe,
            _ => None,
        }
    }
}

/// Every built-in preset. Names follow `<light|dark>-<scheme>` and resolve
/// through [`theme_preset`]. This array keeps each scheme's light and dark
/// variants adjacent; the `/colorscheme` picker groups all light palettes
/// before dark ones and sorts each group by scheme name.
pub static THEME_PRESETS: &[ThemePreset] = &[
    ThemePreset {
        name: "light-ayu",
        description: "Ayu Light (readability adapted)",
        // ayu-theme/ayu-colors themes/light.yaml; text accents are darkened
        // for the TUI's small text while keeping the green/orange/red roles.
        background: Some("#fcfcfc"),
        normal: Some("#5c6166"),
        comment: Some("#6c727b"),
        string: Some("#587600"),
        function: Some("#996000"),
        error: Some("#bf3434"),
        diff_add: Some("#387b28"),
        diff_delete: Some("#bf344b"),
        panel: Some("#f8f9fa"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-ayu",
        description: "Ayu Dark (readability adapted)",
        // ayu-theme/ayu-colors themes/dark.yaml, not the Mirage variant.
        // Comments are lifted so they remain readable on the dark page.
        background: Some("#10141c"),
        normal: Some("#bfbdb6"),
        comment: Some("#858f9b"),
        string: Some("#aad94c"),
        function: Some("#ffb454"),
        error: Some("#f07178"),
        diff_add: Some("#70bf56"),
        diff_delete: Some("#f26d78"),
        panel: Some("#141821"),
        stripe: None,
    },
    ThemePreset {
        name: "light-catppuccin",
        description: "Catppuccin Latte",
        background: Some("#eff1f5"),
        normal: Some("#4c4f69"),
        comment: Some("#8c8fa1"),
        string: Some("#df8e1d"),
        function: Some("#1e66f5"),
        error: Some("#d20f39"),
        diff_add: Some("#40a02b"),
        diff_delete: Some("#d20f39"),
        panel: Some("#e6e9ef"),
        stripe: None,
    },
    ThemePreset {
        name: "light-cornell",
        description: "Cornell Notes (cold white paper, soft ink)",
        // A cold white page with white cue panels, the way a Cornell sheet
        // reads under daylight: the two whites separate the columns without a
        // hard border. The page and its rules are neutral rather than blue:
        // a tinted page reads as a screen wash, not as paper. Text is grey ink
        // rather than black, so the page stays soft while every slot keeps at
        // least 4.5:1 contrast.
        background: Some("#f8f8f8"),
        normal: Some("#4a545e"),
        comment: Some("#646f7a"),
        string: Some("#4f6b58"),
        function: Some("#44648a"),
        error: Some("#99504d"),
        diff_add: Some("#4f6e59"),
        diff_delete: Some("#99504d"),
        panel: Some("#ffffff"),
        // One step below the page, the way a ruled page reads at arm's length.
        stripe: Some("#ededed"),
    },
    ThemePreset {
        name: "dark-cornell",
        description: "Cornell Notes (black board, light grey chalk)",
        // The same page at night: a black board with light grey chalk rather
        // than pure white, and panels one shade up from the board. The accents
        // keep only a trace of hue so the page reads as monochrome.
        background: Some("#000000"),
        normal: Some("#9a9a9a"),
        comment: Some("#868686"),
        string: Some("#94a094"),
        function: Some("#9fabb8"),
        error: Some("#b89a97"),
        diff_add: Some("#95a695"),
        diff_delete: Some("#b89a97"),
        panel: Some("#141414"),
        stripe: Some("#0b0b0b"),
    },
    ThemePreset {
        name: "light-delek",
        description: "Vim Delek",
        background: Some("#ffffff"),
        normal: Some("#000000"),
        comment: Some("#ee0000"),
        string: Some("#00cd00"),
        function: Some("#008b8b"),
        error: Some("#ff0000"),
        diff_add: Some("#5f875f"),
        diff_delete: Some("#af5faf"),
        panel: Some("#add8e6"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-desert",
        description: "Vim Desert",
        background: Some("#333333"),
        normal: Some("#ffffff"),
        comment: Some("#6dceeb"),
        string: Some("#ffa0a0"),
        function: Some("#89fb98"),
        error: Some("#ff0000"),
        diff_add: Some("#5f875f"),
        diff_delete: Some("#af5faf"),
        panel: Some("#666666"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-dracula",
        description: "Dracula",
        background: Some("#282a36"),
        normal: Some("#f8f8f2"),
        comment: Some("#6272a4"),
        string: Some("#f1fa8c"),
        function: Some("#50fa7b"),
        error: Some("#ff5555"),
        diff_add: Some("#50fa7b"),
        diff_delete: Some("#ff5555"),
        panel: Some("#44475a"),
        stripe: None,
    },
    ThemePreset {
        name: "light-eink",
        description: "E-ink Paper",
        // High-contrast ink on warm paper with only a trace of color, so the
        // UI stays readable on grayscale panels and in bright ambient light.
        background: Some("#f4f2ec"),
        normal: Some("#23231f"),
        comment: Some("#7d7a70"),
        string: Some("#46574a"),
        function: Some("#2c4657"),
        error: Some("#8a3a30"),
        diff_add: Some("#46574a"),
        diff_delete: Some("#8a3a30"),
        panel: Some("#e9e6dc"),
        stripe: None,
    },
    ThemePreset {
        name: "light-eix",
        description: "eix Light",
        // The house light palette: a paper-white page with near-black ink,
        // muted sea-green literals and a clear blue for functions, so long
        // English text and formulas read like print rather than a glowing
        // syntax theme.
        background: Some("#fcfdfd"),
        normal: Some("#333333"),
        comment: Some("#999999"),
        string: Some("#80b979"),
        function: Some("#1e66f5"),
        error: Some("#ec5f66"),
        diff_add: Some("#80b979"),
        diff_delete: Some("#ec5f66"),
        panel: Some("#ebeeef"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-eix",
        description: "eix Dark",
        // The same hue roles and accent values as `light-eix`, on a deep
        // blue-grey page instead of white: paper-white ink, muted grey
        // comments, and sea-green/blue/coral accents, every slot still above
        // 3.5:1 against the page.
        background: Some("#171b1c"),
        normal: Some("#d8dad8"),
        comment: Some("#99a09e"),
        string: Some("#80b979"),
        function: Some("#1e66f5"),
        error: Some("#ec5f66"),
        diff_add: Some("#80b979"),
        diff_delete: Some("#ec5f66"),
        panel: Some("#202627"),
        stripe: None,
    },
    ThemePreset {
        name: "light-everforest",
        description: "Everforest Light Medium (readability adapted)",
        // sainnhe/everforest autoload/everforest.vim, medium backgrounds.
        // Muted light accents are darkened without changing their hue roles.
        background: Some("#fdf6e3"),
        normal: Some("#5c6a72"),
        comment: Some("#606e5e"),
        string: Some("#5c6b00"),
        function: Some("#256b91"),
        error: Some("#bc3937"),
        diff_add: Some("#5c6b00"),
        diff_delete: Some("#bc3937"),
        panel: Some("#f4f0d9"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-everforest",
        description: "Everforest Dark Medium",
        background: Some("#2d353b"),
        normal: Some("#d3c6aa"),
        comment: Some("#9da9a0"),
        string: Some("#a7c080"),
        function: Some("#7fbbb3"),
        error: Some("#e67e80"),
        diff_add: Some("#a7c080"),
        diff_delete: Some("#e67e80"),
        panel: Some("#343f44"),
        stripe: None,
    },
    ThemePreset {
        name: "light-github",
        description: "GitHub Light / Primer",
        background: Some("#ffffff"),
        normal: Some("#1f2328"),
        comment: Some("#656d76"),
        string: Some("#032f62"),
        function: Some("#8250df"),
        error: Some("#cf222e"),
        diff_add: Some("#1a7f37"),
        diff_delete: Some("#cf222e"),
        panel: Some("#f6f8fa"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-github",
        description: "GitHub Dark / Primer",
        background: Some("#0d1117"),
        normal: Some("#e6edf3"),
        comment: Some("#8b949e"),
        string: Some("#a5d6ff"),
        function: Some("#d2a8ff"),
        error: Some("#ff7b72"),
        diff_add: Some("#3fb950"),
        diff_delete: Some("#f85149"),
        panel: Some("#161b22"),
        stripe: None,
    },
    ThemePreset {
        name: "light-gruvbox",
        description: "Gruvbox Light (readability adapted)",
        // morhetz/gruvbox colors/gruvbox.vim: bg0 #fbf1c7, fg1 #3c3836,
        // gray #928374, green #79740e, blue #076678, red #9d0006.
        // Comments and green sit just under 4.5:1 on the cream page, so both
        // are darkened by one step; blue and red already pass.
        background: Some("#fbf1c7"),
        normal: Some("#3c3836"),
        comment: Some("#73675b"),
        string: Some("#706b0d"),
        function: Some("#076678"),
        error: Some("#9d0006"),
        diff_add: Some("#706b0d"),
        diff_delete: Some("#9d0006"),
        panel: Some("#ebdbb2"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-gruvbox",
        description: "Gruvbox Dark",
        background: Some("#282828"),
        normal: Some("#ebdbb2"),
        comment: Some("#928374"),
        string: Some("#b8bb26"),
        function: Some("#fabd2f"),
        error: Some("#fb4934"),
        diff_add: Some("#98971a"),
        diff_delete: Some("#cc241d"),
        panel: Some("#3c3836"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-kanagawa",
        description: "Kanagawa Wave (readability adapted)",
        // rebelot/kanagawa.nvim lua/kanagawa/colors.lua, Wave palette.
        // Lift comments and diff text; diff slots are foregrounds, not fills.
        background: Some("#1f1f28"),
        normal: Some("#dcd7ba"),
        comment: Some("#96958b"),
        string: Some("#98bb6c"),
        function: Some("#7e9cd8"),
        error: Some("#ff5d62"),
        diff_add: Some("#90ad82"),
        diff_delete: Some("#e46876"),
        panel: Some("#2a2a37"),
        stripe: None,
    },
    ThemePreset {
        name: "light-modus",
        description: "Modus Operandi",
        // protesilaos/modus-themes modus-themes.el, standard palettes.
        background: Some("#ffffff"),
        normal: Some("#000000"),
        comment: Some("#595959"),
        string: Some("#006800"),
        function: Some("#0031a9"),
        error: Some("#a60000"),
        diff_add: Some("#316500"),
        diff_delete: Some("#a60000"),
        panel: Some("#f2f2f2"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-modus",
        description: "Modus Vivendi",
        background: Some("#000000"),
        normal: Some("#ffffff"),
        comment: Some("#989898"),
        string: Some("#44bc44"),
        function: Some("#2fafff"),
        error: Some("#ff5f59"),
        diff_add: Some("#70b900"),
        diff_delete: Some("#ff5f59"),
        panel: Some("#1e1e1e"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-molokai",
        description: "Vim Molokai (readability adapted)",
        // tomasr/molokai colors/molokai.vim: Black #1b1d1e page, OffWhite
        // #f8f8f2 ink, Grey #75715e comments, Yellow #e6db74 strings,
        // Cyan #66d9ef functions, Green #a6e22e identifiers, orange #fd971f
        // operators and Pink #f92672 statements.
        // Grey is only 3.5:1 on the page and Pink sits at 4.5:1, so both are
        // lifted one step; the other hues already clear 4.5:1 unchanged.
        background: Some("#1b1d1e"),
        normal: Some("#f8f8f2"),
        comment: Some("#98937c"),
        string: Some("#e6db74"),
        function: Some("#66d9ef"),
        error: Some("#fb3f7e"),
        diff_add: Some("#a6e22e"),
        diff_delete: Some("#fb3f7e"),
        panel: Some("#293739"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-monokai",
        description: "Sublime Text Monokai",
        background: Some("#272822"),
        normal: Some("#f8f8f2"),
        comment: Some("#75715e"),
        string: Some("#e6db74"),
        function: Some("#66d9ef"),
        error: Some("#f92672"),
        diff_add: Some("#a6e22e"),
        diff_delete: Some("#f92672"),
        panel: Some("#3e3d32"),
        stripe: None,
    },
    ThemePreset {
        name: "light-ocean",
        description: "Ocean (sunlit swell, sea foam)",
        // Sun on open water: the page is sea foam, the body text is the deep
        // water below it, and strings and functions are the two blues a wave
        // shows as it turns over. Errors keep a coral edge. Flat by design:
        // the swell belongs in the colors, not in ruled rows.
        background: Some("#eef8fb"),
        normal: Some("#16414f"),
        comment: Some("#3f6b79"),
        string: Some("#0b6b84"),
        function: Some("#1b5a8c"),
        error: Some("#a8483a"),
        diff_add: Some("#11705a"),
        diff_delete: Some("#a8483a"),
        panel: Some("#ffffff"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-ocean",
        description: "Ocean (night swell, luminous foam)",
        // The same water after dark: the page drops to the deep, the body
        // text becomes breaking foam, and strings and functions carry the lit
        // face of the wave. Foam stays just short of pure white so it glows
        // without burning into the terminal. Flat like its sibling.
        background: Some("#04161d"),
        normal: Some("#cfeff5"),
        comment: Some("#8cb4bd"),
        string: Some("#7ee6f0"),
        function: Some("#5ac8f5"),
        error: Some("#ff9e8a"),
        diff_add: Some("#7ff0c8"),
        diff_delete: Some("#ff9e8a"),
        panel: Some("#0b2831"),
        stripe: None,
    },
    ThemePreset {
        name: "light-one",
        description: "Atom One Light",
        background: Some("#fafafa"),
        normal: Some("#383a42"),
        comment: Some("#a0a1a7"),
        string: Some("#c18401"),
        function: Some("#4078f2"),
        error: Some("#e45649"),
        diff_add: Some("#50a14f"),
        diff_delete: Some("#e45649"),
        panel: Some("#f0f0f1"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-one",
        description: "Atom One Dark",
        background: Some("#282c34"),
        normal: Some("#abb2bf"),
        comment: Some("#5c6370"),
        string: Some("#e5c07b"),
        function: Some("#61afef"),
        error: Some("#e06c75"),
        diff_add: Some("#98c379"),
        diff_delete: Some("#e06c75"),
        panel: Some("#21252b"),
        stripe: None,
    },
    ThemePreset {
        name: "light-papercolor",
        description: "PaperColor Light (readability adapted)",
        // NLKNguyen/papercolor-theme colors/PaperColor.vim, default light.
        // Darken grey comments and green text for the light paper background.
        background: Some("#eeeeee"),
        normal: Some("#444444"),
        comment: Some("#6c6c6c"),
        string: Some("#4f7100"),
        function: Some("#005f87"),
        error: Some("#af0000"),
        diff_add: Some("#007000"),
        diff_delete: Some("#af0000"),
        panel: Some("#e4e4e4"),
        stripe: None,
    },
    ThemePreset {
        name: "light-peachpuff",
        description: "Vim PeachPuff (readability adapted)",
        // Vim's $VIMRUNTIME/colors/peachpuff.vim with X11 names: Normal is
        // Black on PeachPuff #ffdab9, Comment #406090, Constant #c00058,
        // Identifier #2e8b57, Statement #a52a2a.
        // SeaGreen is only 3.2:1 on the peach page, so it is darkened one step
        // to #23704a; the other accents already clear 4.5:1 unchanged.
        background: Some("#ffdab9"),
        normal: Some("#000000"),
        comment: Some("#406090"),
        string: Some("#c00058"),
        function: Some("#23704a"),
        error: Some("#a52a2a"),
        diff_add: Some("#23704a"),
        diff_delete: Some("#a52a2a"),
        panel: Some("#ffe4c4"),
        // The peach page stays flat: no alternate-row rule, unlike Cornell.
        stripe: None,
    },
    ThemePreset {
        name: "dark-ron",
        description: "Vim Ron",
        background: Some("#000000"),
        normal: Some("#00ffff"),
        comment: Some("#00ff00"),
        string: Some("#00ffff"),
        function: Some("#ffff00"),
        error: Some("#ff0000"),
        diff_add: Some("#5f875f"),
        diff_delete: Some("#af5faf"),
        panel: Some("#444444"),
        stripe: None,
    },
    ThemePreset {
        name: "light-rose-pine",
        description: "Rosé Pine Dawn",
        background: Some("#faf4ed"),
        normal: Some("#464261"),
        comment: Some("#9893a5"),
        string: Some("#ea9d34"),
        function: Some("#286983"),
        error: Some("#b4637a"),
        diff_add: Some("#56949f"),
        diff_delete: Some("#b4637a"),
        panel: Some("#f2e9e1"),
        stripe: None,
    },
    ThemePreset {
        name: "light-sixteen",
        description: "Sublime Text Sixteen",
        // Sublime's Sixteen: a white canvas with grey ink and Chris Kempson's
        // base16 accents. Values come from the shipped
        // Sixteen.sublime-color-scheme variables.
        background: Some("#ffffff"),
        normal: Some("#545454"),
        comment: Some("#b8b8b8"),
        string: Some("#9dbf40"),
        function: Some("#3c97dd"),
        error: Some("#d2322d"),
        diff_add: Some("#9dbf40"),
        diff_delete: Some("#d2322d"),
        panel: Some("#ededed"),
        stripe: None,
    },
    ThemePreset {
        name: "light-solarized",
        description: "Solarized Light (readability adapted)",
        // ethanschoonover/solarized: base3 #fdf6e3 page, base01 #586e75 ink,
        // base1 #93a1a1 comments, green #859900, blue #268bd2, red #dc322f,
        // base2 #eee8d5 panels. Solarized's own ratios are tuned for base00
        // text; on base3 the comment and accent hues fall short, so each is
        // darkened just enough to reach 4.5:1 while keeping its hue.
        background: Some("#fdf6e3"),
        normal: Some("#586e75"),
        comment: Some("#646d6d"),
        string: Some("#647300"),
        function: Some("#1f71aa"),
        error: Some("#cc2e2b"),
        diff_add: Some("#647300"),
        diff_delete: Some("#cc2e2b"),
        panel: Some("#eee8d5"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-solarized",
        description: "Solarized Dark",
        background: Some("#002b36"),
        normal: Some("#839496"),
        comment: Some("#586e75"),
        string: Some("#2aa198"),
        function: Some("#268bd2"),
        error: Some("#dc322f"),
        diff_add: Some("#859900"),
        diff_delete: Some("#dc322f"),
        panel: Some("#073642"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-vesper",
        description: "Vesper (readability adapted)",
        // raunofreiberg/vesper themes/Vesper-dark-color-theme.json.
        // Use opaque, readable comments instead of the upstream alpha color.
        background: Some("#101010"),
        normal: Some("#ffffff"),
        comment: Some("#8b8b8b"),
        string: Some("#99ffe4"),
        function: Some("#ffc799"),
        error: Some("#ff8080"),
        diff_add: Some("#99ffe4"),
        diff_delete: Some("#ff8080"),
        panel: Some("#1c1c1c"),
        stripe: None,
    },
    ThemePreset {
        name: "dark-zenwritten",
        description: "Zenwritten Dark (readability adapted)",
        // mcchrish/zenbones.nvim extras/kitty/zenwritten_dark.conf.
        // Keep syntax monochrome; reserve the terminal palette's hues for
        // errors and diff text, with a quiet grey panel and readable comments.
        background: Some("#191919"),
        normal: Some("#bbbbbb"),
        comment: Some("#8e8e8e"),
        string: Some("#bbbbbb"),
        function: Some("#c9c9c9"),
        error: Some("#de6e7c"),
        diff_add: Some("#819b69"),
        diff_delete: Some("#de6e7c"),
        panel: Some("#303030"),
        stripe: None,
    },
];

//! A formula in LaTeX as Typst writes it, for documents that become Typst ones. What this does not
//! know answers `None`: the formula is then kept as it is, as code, rather than changed.

use std::iter::Peekable;
use std::str::Chars;

/// The names that differ. What is called the same in both (the Greek letters, `sin`) is not here.
const NAMES: &[(&str, &str)] = &[
    ("cdot", "dot.op"), ("cdots", "dots.c"), ("ldots", "dots.h"), ("dots", "dots.h"), ("vdots", "dots.v"), ("ddots", "dots.down"),
    ("infty", "infinity"), ("partial", "partial"), ("nabla", "nabla"), ("hbar", "planck"), ("ell", "ell"), ("emptyset", "emptyset"), ("varnothing", "emptyset"),
    ("leq", "<="), ("le", "<="), ("geq", ">="), ("ge", ">="), ("neq", "!="), ("ne", "!="), ("ll", "<<"), ("gg", ">>"), ("lt", "<"), ("gt", ">"),
    ("approx", "approx"), ("equiv", "equiv"), ("sim", "tilde.op"), ("simeq", "tilde.eq"), ("cong", "tilde.equiv"), ("propto", "prop"),
    ("times", "times"), ("div", "div"), ("pm", "plus.minus"), ("mp", "minus.plus"), ("circ", "compose"), ("bullet", "bullet"), ("star", "star.op"), ("ast", "ast.op"),
    ("oplus", "plus.o"), ("otimes", "times.o"), ("odot", "dot.o"), ("wedge", "and"), ("land", "and"), ("vee", "or"), ("lor", "or"), ("neg", "not"), ("lnot", "not"),
    ("in", "in"), ("notin", "in.not"), ("ni", "in.rev"), ("subset", "subset"), ("subseteq", "subset.eq"), ("supset", "supset"), ("supseteq", "supset.eq"),
    ("cup", "union"), ("cap", "inter"), ("setminus", "without"), ("bigcup", "union.big"), ("bigcap", "inter.big"), ("bigoplus", "plus.o.big"), ("bigotimes", "times.o.big"),
    ("forall", "forall"), ("exists", "exists"), ("to", "->"), ("rightarrow", "->"), ("leftarrow", "<-"), ("gets", "<-"), ("leftrightarrow", "<->"),
    ("Rightarrow", "=>"), ("Leftarrow", "arrow.l.double"), ("Leftrightarrow", "<=>"), ("implies", "==>"), ("iff", "<==>"), ("mapsto", "|->"), ("longrightarrow", "-->"),
    ("uparrow", "arrow.t"), ("downarrow", "arrow.b"), ("hookrightarrow", "arrow.r.hook"),
    ("sum", "sum"), ("prod", "product"), ("int", "integral"), ("iint", "integral.double"), ("oint", "integral.cont"), ("coprod", "product.co"),
    ("langle", "chevron.l"), ("rangle", "chevron.r"), ("lfloor", "floor.l"), ("rfloor", "floor.r"), ("lceil", "ceil.l"), ("rceil", "ceil.r"),
    ("mid", "|"), ("vert", "|"), ("Vert", "||"), ("|", "||"), ("parallel", "parallel"), ("perp", "perp"), ("angle", "angle"), ("prime", "prime"),
    ("quad", "quad"), ("qquad", "wide"), (",", "thin"), (";", "thick"), (":", "med"), ("!", ""), (" ", "space"), ("{", "brace.l"), ("}", "brace.r"),
    ("%", "%"), ("&", "\\&"), ("#", "\\#"), ("$", "\\$"), ("_", "\\_"),
    ("epsilon", "epsilon.alt"), ("varepsilon", "epsilon"), ("phi", "phi.alt"), ("varphi", "phi"), ("vartheta", "theta.alt"), ("varrho", "rho.alt"), ("varsigma", "sigma.alt"), ("varpi", "pi.alt"),
    ("Re", "Re"), ("Im", "Im"), ("aleph", "aleph"), ("top", "top"), ("bot", "bot"), ("models", "models"), ("vdash", "tack.r"), ("therefore", "therefore"), ("because", "because"),
    ("displaystyle", ""), ("textstyle", ""), ("limits", ""), ("nolimits", ""), ("nonumber", ""), ("notag", ""), ("left", ""), ("right", ""),
    ("big", ""), ("Big", ""), ("bigg", ""), ("Bigg", ""), ("bigl", ""), ("bigr", ""), ("Bigl", ""), ("Bigr", ""), ("biggl", ""), ("biggr", ""), ("Biggl", ""), ("Biggr", ""), ("(", ""), (")", ""), ("[", ""), ("]", ""),
    ("coloneqq", ":="), ("eqqcolon", "=:"), ("space", "space"), ("rarr", "->"), ("larr", "<-"), ("bigm", ""), ("Bigm", ""),
    ("lbrace", "brace.l"), ("rbrace", "brace.r"), ("impliedby", "<=="), ("Longrightarrow", "==>"), ("Longleftarrow", "<=="), ("Longleftrightarrow", "<==>"),
];
/// Called the same.
const SAME: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "zeta", "eta", "theta", "iota", "kappa", "lambda", "mu", "nu", "xi", "omicron", "pi", "rho", "sigma", "tau", "upsilon", "chi", "psi", "omega",
    "Gamma", "Delta", "Theta", "Lambda", "Xi", "Pi", "Sigma", "Upsilon", "Phi", "Psi", "Omega",
    "sin", "cos", "tan", "cot", "sec", "csc", "sinh", "cosh", "tanh", "arcsin", "arccos", "arctan", "exp", "log", "ln", "lim", "max", "min", "sup", "inf", "det", "dim", "ker", "deg", "gcd", "arg", "Pr", "mod", "liminf", "limsup", "hom",
];
/// What takes one argument.
const CALLS: &[(&str, &str)] = &[
    ("sqrt", "sqrt"), ("hat", "hat"), ("widehat", "hat"), ("tilde", "tilde"), ("widetilde", "tilde"), ("bar", "macron"), ("overline", "overline"), ("underline", "underline"),
    ("vec", "arrow"), ("dot", "dot"), ("ddot", "dot.double"), ("mathbb", "bb"), ("mathcal", "cal"), ("mathscr", "scr"), ("mathfrak", "frak"), ("mathbf", "bold"), ("boldsymbol", "bold"), ("bm", "bold"),
    ("mathrm", "upright"), ("mathtt", "mono"), ("mathit", "italic"), ("overbrace", "overbrace"), ("underbrace", "underbrace"),
];

/// Called the same as in Typst.
pub(crate) fn is_name(word: &str) -> bool {
    SAME.contains(&word)
}

/// `lenient`: with what is not known as it is.
pub(crate) fn to_typst(tex: &str, lenient: bool) -> Option<String> {
    let mut tex = Tex { it: tex.trim().chars().peekable(), deep: 0, lenient };
    let out = tex.until(End::All)?;
    // What it opens it also closes, or it would not be read.
    Some(tidy(&out))
}

/// As one would write it: no more spaces than it needs, but in what is quoted.
fn tidy(out: &str) -> String {
    let mut tidy = String::new();
    for (i, part) in out.split('"').enumerate() {
        if i > 0 { tidy.push('"') }
        if i % 2 == 1 {
            tidy.push_str(part);
            continue;
        }
        for c in part.chars() {
            let close = matches!(c, ',' | ')' | ';');
            if c.is_whitespace() {
                if !tidy.is_empty() && !tidy.ends_with([' ', '(']) { tidy.push(' ') }
                continue;
            }
            if close && tidy.ends_with(' ') && !tidy.ends_with("\\ ") { tidy.pop(); }
            tidy.push(c);
        }
    }
    tidy.trim().to_string()
}

/// The script `c` with `arg` in it.
fn script(c: char, arg: &str) -> String {
    let arg = arg.trim();
    let alone = arg.chars().count() == 1 && arg.chars().all(char::is_alphanumeric) || arg.len() > 1 && arg.bytes().all(|b| b.is_ascii_digit());
    if alone { format!("{c}{arg}") } else { format!("{c}({arg})") }
}

#[derive(PartialEq, Clone, Copy)]
enum End {
    All,
    Brace,
    Bracket,
    Environment,
}

struct Tex<'a> {
    it: Peekable<Chars<'a>>,
    /// Inside the arguments of so many calls, where commas and brackets have a meaning.
    deep: usize,
    lenient: bool,
}

impl Tex<'_> {
    fn until(&mut self, end: End) -> Option<String> {
        let mut out = String::new();
        loop {
            match self.it.peek().copied() {
                None => return (end == End::All).then_some(out),
                Some('}') => {
                    self.it.next();
                    return (end == End::Brace).then_some(out);
                }
                Some(']') if end == End::Bracket => {
                    self.it.next();
                    return Some(out);
                }
                Some('\\') if end == End::Environment && self.comes("\\end") => return Some(out),
                _ => {}
            }
            // `a \over b`, in the middle of what it is of.
            if let Some(call) = [("\\over", "frac"), ("\\choose", "binom")].iter().find(|c| self.comes(c.0) && !self.it.clone().nth(c.0.len()).is_some_and(|c| c.is_ascii_alphabetic())) {
                for _ in call.0.chars() {
                    self.it.next();
                }
                let below = self.until(end)?;
                let free = |s: &str| !s.contains([',', ';', '(', ')']);
                return (free(&out) && free(&below)).then(|| format!("{}({out}, {below})", call.1));
            }
            let one = self.one()?;
            // A script of nothing.
            if out.trim().is_empty() && one.starts_with(['^', '_']) {
                out.push_str(" \"\"");
            }
            if !matches!(one.chars().next(), Some('^' | '_' | '\'')) {
                out.push(' ');
            }
            out.push_str(&one);
        }
    }

    fn comes(&self, what: &str) -> bool {
        let mut it = self.it.clone();
        what.chars().all(|c| it.next() == Some(c))
    }

    fn name(&mut self) -> String {
        let mut name = String::new();
        while let Some(c) = self.it.next_if(char::is_ascii_alphabetic) {
            name.push(c);
        }
        if name.is_empty() { name.extend(self.it.next()) }
        name
    }

    fn space(&mut self) {
        while self.it.next_if(|c| c.is_whitespace()).is_some() {}
    }

    /// What a command or a script takes: a group, or the next thing. As an argument of a call.
    fn arg(&mut self) -> Option<String> {
        self.space();
        self.deep += 1;
        let arg = if self.it.next_if_eq(&'{').is_some() { self.until(End::Brace) } else { self.one() };
        self.deep -= 1;
        arg
    }

    /// The text of a group, as it is written.
    fn words(&mut self) -> Option<String> {
        self.space();
        self.it.next_if_eq(&'{')?;
        let mut words = String::new();
        let mut deep = 0;
        loop {
            match self.it.next()? {
                '}' if deep == 0 => return Some(words),
                '$' => return None,
                '\\' if self.it.peek().is_some_and(|c| "_$%&#{}".contains(*c)) => words.extend(self.it.next()),
                c => {
                    deep += i32::from(c == '{') - i32::from(c == '}');
                    words.push(c);
                }
            }
        }
    }

    fn one(&mut self) -> Option<String> {
        let c = self.it.next()?;
        Some(match c {
            '{' => self.until(End::Brace)?,
            '^' | '_' => script(c, &self.arg()?),
            '\\' => self.command()?,
            '~' => "space.nobreak".into(),
            '/' => "\\/".into(),
            '"' | '#' | '$' | '@' | '`' => format!("\\{c}"),
            // Between the arguments of a call these would part or end them.
            ',' if self.deep > 0 => "comma".into(),
            ';' if self.deep > 0 => "semi".into(),
            ':' if self.deep > 0 => "colon".into(),
            '(' if self.deep > 0 => "paren.l".into(),
            ')' if self.deep > 0 => "paren.r".into(),
            '[' if self.deep > 0 => "bracket.l".into(),
            ']' if self.deep > 0 => "bracket.r".into(),
            c if c.is_ascii_digit() => {
                let mut n = c.to_string();
                while let Some(d) = self.it.next_if(|c| c.is_ascii_digit() || *c == '.') {
                    n.push(d);
                }
                if n.ends_with('.') { n.insert(n.len() - 1, ' ') }
                n
            }
            c => c.to_string(),
        })
    }

    fn command(&mut self) -> Option<String> {
        let name = self.name();
        if name == "\\" || name == "newline" {
            return Some("\\\n".into());
        }
        // `\left.` is nothing to see.
        if name == "left" || name == "right" {
            self.space();
            self.it.next_if_eq(&'.');
            return Some(String::new());
        }
        if let Some((_, to)) = NAMES.iter().find(|n| n.0 == name) {
            return Some(to.to_string());
        }
        if SAME.contains(&&*name) {
            return Some(name);
        }
        if name == "sqrt" {
            self.space();
            if self.it.next_if_eq(&'[').is_some() {
                self.deep += 1;
                let root = self.until(End::Bracket);
                self.deep -= 1;
                return Some(format!("root({}, {})", root?, self.arg()?));
            }
        }
        if let Some((_, to)) = CALLS.iter().find(|n| n.0 == name) {
            return Some(format!("{to}({})", self.arg()?));
        }
        match &*name {
            "frac" | "dfrac" | "tfrac" => Some(format!("frac({}, {})", self.arg()?, self.arg()?)),
            // Words in it stand upright.
            "mathsf" => Some(format!("upright(sans({}))", self.arg()?)),
            "bmod" => Some("mod".into()),
            "pmod" => Some(format!("quad \"(\"mod {}\")\"", self.arg()?)),
            "$" => Some("\\$".into()),
            "xleftarrow" => Some(format!("limits(<--)^({})", self.arg()?)),
            "binom" => Some(format!("binom({}, {})", self.arg()?, self.arg()?)),
            "text" | "textrm" | "mbox" => Some(format!("\"{}\"", quoted(&self.words()?))),
            "texttt" => Some(format!("mono(\"{}\")", quoted(&self.words()?))),
            "textit" => Some(format!("italic(\"{}\")", quoted(&self.words()?))),
            // Struck through, as it is in LaTeX.
            "not" => {
                self.space();
                let it = self.one()?;
                let known = [("=>", "arrow.r.double.not"), ("<=>", "arrow.l.r.double.not"), ("in", "in.not"), ("=", "!="), ("equiv", "equiv.not"), ("subset", "subset.not"), ("->", "arrow.r.not")];
                known.iter().find(|k| k.0 == it).map(|k| k.1.to_string())
            }
            "textbf" => Some(format!("bold(\"{}\")", quoted(&self.words()?))),
            "boxed" => Some(format!("#box(stroke: 0.5pt, inset: (x: 6pt), outset: (y: 6pt), $ {} $)", self.arg()?)),
            "underset" => self.arg().zip(self.arg()).map(|(under, it)| format!("limits({it})_({under})")),
            "overset" | "stackrel" => self.arg().zip(self.arg()).map(|(over, it)| format!("limits({it})^({over})")),
            "xrightarrow" => Some(format!("limits(-->)^({})", self.arg()?)),
            "operatorname" => Some(format!("op(\"{}\")", quoted(&self.words()?))),
            "begin" => self.environment(),
            // As it was written, for all to see.
            _ if self.lenient => Some(format!("upright(\"\\\\{}\")", quoted(&name))),
            _ => None,
        }
    }

    fn environment(&mut self) -> Option<String> {
        let kind = self.words()?;
        let kind = kind.trim_end_matches('*');
        let delim = match kind {
            "matrix" => Some("#none"),
            "array" => {
                self.words()?;
                Some("#none")
            }
            "pmatrix" => Some("\"(\""),
            "bmatrix" => Some("\"[\""),
            "Bmatrix" => Some("\"{\""),
            "vmatrix" => Some("\"|\""),
            "cases" | "aligned" | "align" | "split" | "gathered" | "equation" => None,
            _ => return None,
        };
        let call = delim.is_some() || kind == "cases";
        self.deep += usize::from(call);
        let inner = self.until(End::Environment);
        self.deep -= usize::from(call);
        let inner = inner?;
        for _ in 0.."\\end".len() {
            self.it.next();
        }
        self.words()?;
        if !call {
            return Some(inner);
        }
        let rows = inner.split("\\\n").map(str::trim).filter(|r| !r.is_empty());
        Some(match delim {
            Some(delim) => {
                let rows: Vec<_> = rows.map(|r| r.split(" &").map(str::trim).collect::<Vec<_>>().join(", ")).collect();
                format!("mat(delim: {delim}, {})", rows.join("; "))
            }
            None => format!("cases({})", rows.collect::<Vec<_>>().join(", ")),
        })
    }
}

fn quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
pub(crate) fn names() -> impl Iterator<Item = String> {
    let plain = NAMES.iter().map(|n| n.1.to_string()).chain(SAME.iter().map(|n| n.to_string()));
    plain.filter(|n| !n.is_empty()).chain(CALLS.iter().map(|n| format!("{}(x)", n.1)))
}

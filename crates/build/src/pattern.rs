//! Compile-time exclude patterns for embedded assets.
//!
//! A pattern matches a resource's `/`-separated key relative to the web root.
//! There is no include filter: the scan collects everything, then subtracts the
//! files matched by any exclude pattern.

/// One compiled exclude pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pattern {
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    /// Literal segment, compared verbatim.
    Literal(String),
    /// Segment containing `*` or `?`; never crosses a `/`.
    Glob(String),
    /// `**`: any number of segments, including zero.
    DeepStar,
}

impl Pattern {
    /// Normalize a user-written pattern and compile it.
    ///
    /// Backslashes are normalized to `/`, a leading `/` is stripped, and a
    /// trailing `/` means "everything under this directory" (`admin/` is
    /// equivalent to `admin/**`). A pattern that normalizes to empty matches
    /// nothing.
    pub(crate) fn new(raw: &str) -> Self {
        let normalized = raw.replace('\\', "/");
        let trimmed = normalized.trim_start_matches('/');
        let mut segments: Vec<Segment> = trimmed
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(compile_segment)
            .collect();
        if trimmed.ends_with('/') {
            segments.push(Segment::DeepStar);
        }
        Self { segments }
    }

    /// Whether this pattern matches the already normalized `key`.
    pub(crate) fn matches(&self, key: &str) -> bool {
        if self.segments.is_empty() {
            return false;
        }
        let parts: Vec<&str> = key.split('/').collect();
        match_segments(&self.segments, &parts)
    }
}

fn compile_segment(segment: &str) -> Segment {
    if segment == "**" {
        Segment::DeepStar
    } else if segment.contains('*') || segment.contains('?') {
        Segment::Glob(segment.to_string())
    } else {
        Segment::Literal(segment.to_string())
    }
}

fn match_segments(pattern: &[Segment], path: &[&str]) -> bool {
    match (pattern.first(), path.first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(_), None) => pattern
            .iter()
            .all(|segment| matches!(segment, Segment::DeepStar)),
        (Some(Segment::DeepStar), _) => {
            // `**` matches zero segments (drop it) or one more path segment.
            match_segments(&pattern[1..], path) || match_segments(pattern, &path[1..])
        }
        (Some(segment), Some(part)) => {
            segment_matches(segment, part) && match_segments(&pattern[1..], &path[1..])
        }
    }
}

fn segment_matches(pattern: &Segment, text: &str) -> bool {
    match pattern {
        Segment::Literal(literal) => literal == text,
        Segment::Glob(glob) => glob_segment(glob, text),
        Segment::DeepStar => unreachable!("deep star is handled by match_segments"),
    }
}

/// Match one glob segment: `*` consumes any run of characters, `?` consumes
/// one; neither can cross a `/`, which the segment split already guarantees.
fn glob_segment(glob: &str, text: &str) -> bool {
    let g: Vec<char> = glob.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut gi, mut ti) = (0, 0);
    let (mut star_g, mut star_t) = (None, None);

    while ti < t.len() {
        if gi < g.len() && (g[gi] == '?' || g[gi] == t[ti]) {
            gi += 1;
            ti += 1;
        } else if gi < g.len() && g[gi] == '*' {
            star_g = Some(gi);
            star_t = Some(ti);
            gi += 1;
        } else if let (Some(sg), Some(st)) = (star_g, star_t) {
            gi = sg + 1;
            star_t = Some(st + 1);
            ti = st + 1;
        } else {
            return false;
        }
    }
    while gi < g.len() && g[gi] == '*' {
        gi += 1;
    }
    gi == g.len()
}

#[cfg(test)]
mod tests {
    use super::Pattern;

    fn matches(pattern: &str, key: &str) -> bool {
        Pattern::new(pattern).matches(key)
    }

    #[test]
    fn exact_paths_match_only_themselves() {
        assert!(matches("private/report.pdf", "private/report.pdf"));
        assert!(!matches("private/report.pdf", "public/report.pdf"));
        assert!(!matches("private/report.pdf", "report.pdf"));
    }

    #[test]
    fn single_segment_star_does_not_cross_directories() {
        assert!(matches("*.map", "app.map"));
        assert!(!matches("*.map", "app.js"));
        // `*` never crosses `/`, so a nested map is kept.
        assert!(!matches("*.map", "assets/app.map"));
    }

    #[test]
    fn deep_star_matches_any_number_of_directories() {
        assert!(matches("**/*.map", "app.map"));
        assert!(matches("**/*.map", "assets/app.map"));
        assert!(matches("**/*.map", "assets/js/app.map"));
        assert!(!matches("**/*.map", "app.js"));
    }

    #[test]
    fn directory_prefix_excludes_everything_beneath_it() {
        assert!(matches("admin/**", "admin/panel.html"));
        assert!(matches("admin/**", "admin/js/app.js"));
        assert!(!matches("admin/**", "admin.js"));
        assert!(!matches("admin/**", "index.html"));
    }

    #[test]
    fn question_mark_matches_one_character_only() {
        assert!(matches("app.j?", "app.js"));
        assert!(!matches("app.j?", "app.j"));
        assert!(!matches("app.j?", "app.jsx"));
    }

    #[test]
    fn backslashes_and_leading_slashes_are_normalized() {
        assert!(matches(r"admin\**", "admin/panel.html"));
        assert!(matches("/admin/**", "admin/panel.html"));
        assert!(matches("assets\\js\\*.js", "assets/js/app.js"));
    }

    #[test]
    fn trailing_slash_is_a_directory_prefix() {
        assert!(matches("admin/", "admin/panel.html"));
        assert!(matches("admin/", "admin/js/app.js"));
        assert!(!matches("admin/", "index.html"));
    }

    #[test]
    fn a_pattern_that_matches_nothing_is_harmless() {
        assert!(!matches("no/such/**", "index.html"));
        assert!(!matches("*.pdf", "app.js"));
        // An empty pattern matches nothing rather than everything.
        assert!(!matches("", "app.js"));
    }
}

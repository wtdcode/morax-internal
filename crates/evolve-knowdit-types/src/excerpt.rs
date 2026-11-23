/// Bounded excerpts of long text (forge output, source files) for tool results, prompts and
/// records. Every cut lands on a char boundary, so multi-byte trace glyphs never split.
pub struct OutputExcerpt;

impl OutputExcerpt {
    /// Last `n` bytes of `s` on a char boundary.
    pub fn tail(s: &str, n: usize) -> String {
        if s.len() <= n {
            return s.to_string();
        }
        let mut start = s.len() - n;
        while start < s.len() && !s.is_char_boundary(start) {
            start += 1;
        }
        format!("…[{} bytes earlier]\n{}", start, &s[start..])
    }

    /// First `n` bytes of `s` on a char boundary.
    pub fn head(s: &str, n: usize) -> String {
        if s.len() <= n {
            return s.to_string();
        }
        let mut end = n;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…[{} bytes truncated]", &s[..end], s.len() - end)
    }
}

#[cfg(test)]
mod tests {
    use super::OutputExcerpt;

    #[test]
    fn cuts_land_on_char_boundaries() {
        // 10 × '┗' = 30 bytes; both cuts fall inside a 3-byte glyph.
        let s = "┗".repeat(10);
        assert!(OutputExcerpt::tail(&s, 20).ends_with(&"┗".repeat(6)));
        assert!(OutputExcerpt::head(&s, 10).starts_with(&"┗".repeat(3)));
        assert_eq!(OutputExcerpt::head("┗━┛", 1_000), "┗━┛");
    }
}

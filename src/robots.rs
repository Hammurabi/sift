//! Robots rules for a single origin. HTTP caching and fetch failures belong to the caller.

#[derive(Debug, Default, Clone)]
pub(super) struct Rules {
    paths: Vec<PathRule>,
    pub(super) delay_ms: u64,
    pub(super) sitemaps: Vec<String>,
}

#[derive(Debug, Clone)]
struct PathRule {
    pattern: String,
    exact_end: bool,
    specificity: usize,
    allow: bool,
}

impl Rules {
    pub(super) fn parse(text: &str, bot: &str) -> Self {
        let bot = product(bot);
        let mut named = Self::default();
        let mut fallback = Self::default();
        let mut sitemaps: Vec<String> = Vec::new();
        let mut has_named = false;
        let (mut specific, mut star, mut started) = (false, false, false);

        for raw in text.trim_start_matches('\u{feff}').split(['\r', '\n']) {
            let line = raw.split_once('#').map_or(raw, |(head, _)| head);
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            match name.as_str() {
                "user-agent" => {
                    if started {
                        (specific, star, started) = (false, false, false);
                    }
                    let agent = product(value);
                    star |= agent == "*";
                    specific |= !agent.is_empty() && agent.eq_ignore_ascii_case(bot);
                    has_named |= specific;
                    continue;
                }
                "sitemap" => {
                    // This is a global hint. The caller must still check URL, scope and DNS.
                    if sitemaps.len() < 128
                        && sitemap_candidate(value)
                        && !sitemaps.iter().any(|s| s == value)
                    {
                        sitemaps.push(value.to_owned());
                    }
                    continue;
                }
                "allow" | "disallow" | "crawl-delay" => started = true,
                _ => continue,
            }

            let group = if specific {
                &mut named
            } else if star {
                &mut fallback
            } else {
                continue;
            };
            if name == "crawl-delay" {
                if let Ok(seconds) = value.parse::<f64>() {
                    if seconds.is_finite() && seconds > 0.0 {
                        group.delay_ms = group.delay_ms.max((seconds * 1000.0).ceil() as u64);
                    }
                }
            } else if value.starts_with('/') || value.starts_with('*') {
                let exact_end = value.ends_with('$');
                let pattern = normalize(value.strip_suffix('$').unwrap_or(value), true);
                group.paths.push(PathRule {
                    specificity: pattern.chars().count() + exact_end as usize,
                    pattern,
                    exact_end,
                    allow: name == "allow",
                });
            }
        }

        let mut rules = if has_named { named } else { fallback };
        rules.sitemaps = sitemaps;
        // Most specific first, with Allow winning a tie.
        rules
            .paths
            .sort_unstable_by_key(|r| std::cmp::Reverse((r.specificity, r.allow)));
        rules
    }

    /// Pass the escaped absolute path, including its query string, without the fragment.
    pub(super) fn allows(&self, path_query: &str) -> bool {
        if self.paths.is_empty() || path_query == "/robots.txt" {
            return true;
        }
        let path = normalize(path_query, false);
        match self.paths.iter().find(|r| r.matches(&path)) {
            Some(rule) => rule.allow,
            None => true,
        }
    }
}

impl PathRule {
    fn matches(&self, path: &str) -> bool {
        // Consume the fixed prefix and (for $) suffix, then find each remaining
        // literal from left to right. No recursion or wildcard backtracking.
        let mut pieces = self.pattern.split('*');
        let Some(mut rest) = path.strip_prefix(pieces.next().unwrap_or("")) else {
            return false;
        };
        if self.exact_end {
            let Some(last) = pieces.next_back() else {
                return rest.is_empty();
            };
            let Some(middle) = rest.strip_suffix(last) else {
                return false;
            };
            rest = middle;
        }
        for part in pieces.filter(|s| !s.is_empty()) {
            let Some((_, tail)) = rest.split_once(part) else {
                return false;
            };
            rest = tail;
        }
        true
    }
}

fn product(agent: &str) -> &str {
    agent
        .trim()
        .split(|c: char| c == '/' || c.is_whitespace())
        .next()
        .unwrap_or("")
}

fn sitemap_candidate(value: &str) -> bool {
    if value.len() > 4096
        || value.contains(['\\', '#'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let Some((protocol, rest)) = value.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    (protocol.eq_ignore_ascii_case("https") || protocol.eq_ignore_ascii_case("http"))
        && !host.is_empty()
        && !host.contains('@')
}

/// One internal character per URI octet. Preserve escaped reserved delimiters
/// as distinct atoms (e.g. %2F cannot become a slash or match a partial escape).
/// Raw UTF-8 and its percent-encoded form compare identically.
fn normalize(value: &str, pattern: bool) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut b = bytes[i];
        i += 1;
        let mut encoded = false;
        if b == b'%' && i + 1 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i] as char).to_digit(16),
                (bytes[i + 1] as char).to_digit(16),
            ) {
                b = (hi * 16 + lo) as u8;
                i += 2;
                encoded = true;
            }
        }
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if (encoded && b.is_ascii() && !unreserved)
            || (!pattern && b == b'*')
            || matches!(b, b'$' | b'%' | b' ')
        {
            out.push(char::from_u32(256 + u32::from(b)).unwrap());
        } else {
            out.push(b as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_merge_and_override_wildcard() {
        let rules = Rules::parse(
            "\u{feff}User-Agent: *\r\nDisallow: /\r\nUser-agent: Someone\n\
             User-Agent: SKIM\nDisallow: /a # comment\nCrawl-delay: 0.75\n\
             User-agent: Skimmer\nDisallow: /b\nUser-agent: skim\n\
             Disallow: /c\nCrawl-Delay: 2.5\nAllow: /cats\nDisallow: /cats\n",
            "Skim/1.0",
        );
        assert!(!rules.allows("/a"));
        assert!(rules.allows("/A"));
        assert!(rules.allows("/b"));
        assert!(!rules.allows("/c"));
        assert!(rules.allows("/cats"));
        assert_eq!(rules.delay_ms, 2500);
    }

    #[test]
    fn anchors_globs_and_queries() {
        let rules = Rules::parse(
            "User-agent: *\nDisallow: /*.pdf$\nDisallow: /a**b*c$\n\
             Disallow: /?sort=*\nAllow: /docs/public.pdf$\n",
            "Skim",
        );
        assert!(!rules.allows("/docs/t.pdf"));
        assert!(rules.allows("/docs/t.pdf?a"));
        assert!(rules.allows("/docs/public.pdf"));
        assert!(!rules.allows("/abc"));
        assert!(!rules.allows("/a11b22c"));
        assert!(rules.allows("/acb"));
        assert!(!rules.allows("/?sort=asc"));
    }

    #[test]
    fn escapes_are_octets() {
        let rules = Rules::parse(
            "User-agent: *\nDisallow: /%62ar/ツ\nDisallow: /x%2Fy\n\
             Disallow: /price%24$\nDisallow: /a%2Ab$\n",
            "Skim",
        );
        assert!(!rules.allows("/bar/%e3%83%84"));
        assert!(!rules.allows("/bar/ツ"));
        assert!(!rules.allows("/x%2fy"));
        assert!(rules.allows("/x/y"));
        assert!(!rules.allows("/price$"));
        assert!(!rules.allows("/a*b"));
        assert!(rules.allows("/azb"));
    }

    #[test]
    fn empty_no_match_and_global_sitemaps() {
        let rules = Rules::parse(
            "Disallow: /\rUser-agent: *\rDisallow: /\rUser-agent: skim\r\
             Sitemap: https://example.org/feed.xml\rDisallow:\r\
             Sitemap: https://example.org/feed.xml\rSitemap: data:bad\r\
             Sitemap: https:///bad\rCrawl-delay: NaN\r",
            "Skim",
        );
        assert!(rules.allows("/"));
        assert_eq!(rules.delay_ms, 0);
        assert_eq!(rules.sitemaps, vec!["https://example.org/feed.xml"]);
        assert!(Rules::default().allows("/path"));
        let block = Rules::parse("User-agent: *\nDisallow: /", "Skim");
        assert!(!block.allows("/path"));
        assert!(block.allows("/robots.txt"));
    }
}

use std::time::Duration;

use clap::{Parser, builder::ValueHint};
use clap_verbosity_flag::{Verbosity, WarnLevel};
use jiff::{Span, SpanRelativeTo};
use url::Url;

fn parse_duration(s: &str) -> Result<Duration, jiff::Error> {
    let span: Span = s.parse()?;
    let signed = span.to_duration(SpanRelativeTo::days_are_24_hours())?;
    Duration::try_from(signed)
}

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// The URL to a sitemap.
    #[arg(value_hint=ValueHint::Url)]
    pub url: Url,
    /// Do NOT use request cache stored on disk.
    ///
    /// Note that the cache only prevents refetching if the sitemap source
    /// responds with a 429. In this case, we respect Retry-After, or default to
    /// 4h. Otherwise, the existence of a cache file just allows sitemap2urllist
    /// to respect `ETag` and `Last-Modified` headers for conditional requests.
    #[arg(long)]
    pub no_cache: bool,
    /// Discard all cached requests older than this duration
    #[arg(
        long,
        value_parser = parse_duration,
        default_value = "30d"
    )]
    pub max_cache_age: Duration,
    #[command(flatten)]
    pub verbose: Verbosity<WarnLevel>,
}

#[cfg(test)]
impl Default for Args {
    fn default() -> Self {
        Args {
            // `Url` has no `Default`; tests that need a placeholder override `url`
            // anyway, so any well-formed URL works here.
            url: Url::parse("https://example.invalid/sitemap.xml").expect("valid url"),
            no_cache: false,
            // 720 hours == 30 days, mirroring the clap `default_value = "30d"`.
            max_cache_age: Duration::from_hours(720),
            verbose: Verbosity::default(),
        }
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use clap::Parser;

    use crate::args::Args;

    #[test]
    fn verify_app() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }

    // Warnings (redirects, cache write failures, stale caches) must be visible
    // without any -v flags; they tell the user something needs attention.
    #[test]
    fn warnings_are_visible_by_default() {
        let args = Args::try_parse_from(["sitemap2urllist", "https://example.com/sitemap.xml"])
            .expect("minimal args parse");
        assert_eq!(
            args.verbose.tracing_level_filter(),
            clap_verbosity_flag::tracing::LevelFilter::WARN
        );
    }

    #[test]
    fn max_cache_age_parses_friendly_and_iso_durations() {
        for (raw, expected) in [
            ("30d", Duration::from_hours(720)),
            ("2w", Duration::from_hours(336)),
            ("1h 30m", Duration::from_mins(90)),
            ("0s", Duration::ZERO),
            ("PT4H", Duration::from_hours(4)),
            ("P30D", Duration::from_hours(720)),
        ] {
            let args = Args::try_parse_from([
                "sitemap2urllist",
                "--max-cache-age",
                raw,
                "https://example.com/sitemap.xml",
            ])
            .unwrap_or_else(|e| panic!("expected {raw:?} to parse: {e}"));
            assert_eq!(args.max_cache_age, expected, "input {raw:?}");
        }
    }

    #[test]
    fn max_cache_age_rejects_negative_and_calendar_durations() {
        for bad in ["-5s", "1y", "1mo", "P1M", "not-a-duration"] {
            assert!(
                Args::try_parse_from([
                    "sitemap2urllist",
                    "--max-cache-age",
                    bad,
                    "https://example.com/sitemap.xml",
                ])
                .is_err(),
                "expected {bad:?} to fail parsing"
            );
        }
    }
}

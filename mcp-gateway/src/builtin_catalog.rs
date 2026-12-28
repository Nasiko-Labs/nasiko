//! Well-known remote MCP servers that ship with the platform.
//!
//! The server registers each one at boot, owned by the first superuser and shared publicly, so
//! every user sees it without registering it. Nothing here carries a credential: a `bearer` entry
//! takes each user's own key and an `oauth2` entry each user's own sign-in. A new entry is a code
//! change, reviewed like any other; the table is never fetched at runtime.

use crate::logos;

/// One built-in server. `slug` is the connector name.
#[derive(Debug, PartialEq, Eq)]
pub struct BuiltinMcp {
    pub slug: &'static str,
    /// Shown on the card, always ending in " External" (a server run by its vendor, not by us).
    pub display_name: &'static str,
    pub description: &'static str,
    pub url: &'static str,
    /// `none`, `bearer` or `oauth2`.
    pub auth_type: &'static str,
    /// The scopes sign-in asks for when the server's own discovery would not get a refresh token: Anakin
    /// issues one only for `offline_access`, so without it a sign-in lasts an hour.
    pub oauth_scopes: Option<&'static str>,
    /// The vendor's mark (a `data:` image from [`crate::logos`]), stored in the connector's `logo_url`.
    pub logo: &'static str,
    /// How many tools the server offered when this was written; 0 when unknown. Shown until a real
    /// sync has found the tools, which a server that wants a sign-in cannot give before someone connects.
    pub tool_count: u32,
}

pub const BUILTIN_MCP: &[BuiltinMcp] = &[
    BuiltinMcp {
        slug: "deepwiki",
        display_name: "DeepWiki External",
        description: "Ask questions about any public GitHub repository and read its generated documentation. No sign-in needed.",
        url: "https://mcp.deepwiki.com/mcp",
        auth_type: "none",
        oauth_scopes: None,
        logo: logos::DEEPWIKI,
        tool_count: 3,
    },
    BuiltinMcp {
        slug: "context7",
        display_name: "Context7 External",
        description: "Up-to-date, version-specific documentation and code examples for libraries and frameworks. No sign-in needed.",
        url: "https://mcp.context7.com/mcp",
        auth_type: "none",
        oauth_scopes: None,
        logo: logos::CONTEXT7,
        tool_count: 2,
    },
    BuiltinMcp {
        slug: "exa",
        display_name: "Exa External",
        description: "Web search built for AI agents: search the web, find code and company information, and read pages.",
        url: "https://mcp.exa.ai/mcp",
        auth_type: "none",
        oauth_scopes: None,
        logo: logos::EXA,
        tool_count: 2,
    },
    BuiltinMcp {
        slug: "linear",
        display_name: "Linear External",
        description: "Find, create and update Linear issues, projects and comments from your agents.",
        url: "https://mcp.linear.app/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::LINEAR,
        tool_count: 90,
    },
    BuiltinMcp {
        slug: "notion",
        display_name: "Notion External",
        description: "Search, read and write Notion pages and databases in your workspace.",
        url: "https://mcp.notion.com/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::NOTION,
        tool_count: 77,
    },
    BuiltinMcp {
        slug: "sentry",
        display_name: "Sentry External",
        description: "Look into Sentry issues, events and projects to find and understand production errors.",
        url: "https://mcp.sentry.dev/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::SENTRY,
        tool_count: 79,
    },
    BuiltinMcp {
        slug: "atlassian",
        display_name: "Atlassian External",
        description: "Work with Jira issues and Confluence pages from your agents.",
        url: "https://mcp.atlassian.com/v2/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::ATLASSIAN,
        tool_count: 24,
    },
    BuiltinMcp {
        slug: "stripe",
        display_name: "Stripe External",
        description: "Manage Stripe customers, products, invoices and payments, and search the Stripe documentation.",
        url: "https://mcp.stripe.com",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::STRIPE,
        tool_count: 11,
    },
    BuiltinMcp {
        slug: "supabase",
        display_name: "Supabase External",
        description: "Manage Supabase projects, run SQL, apply migrations and inspect logs.",
        url: "https://mcp.supabase.com/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::SUPABASE,
        tool_count: 37,
    },
    BuiltinMcp {
        slug: "neon",
        display_name: "Neon External",
        description: "Manage Neon Postgres projects and branches, run SQL and prepare schema migrations.",
        url: "https://mcp.neon.tech/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::NEON,
        tool_count: 143,
    },
    BuiltinMcp {
        slug: "tavily",
        display_name: "Tavily External",
        description: "Web search, page extraction and crawling tuned for AI agents.",
        url: "https://mcp.tavily.com/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::TAVILY,
        tool_count: 5,
    },
    BuiltinMcp {
        slug: "anakin",
        display_name: "Anakin External",
        description: "Live web data for AI agents: scrape pages and run structured data extraction.",
        url: "https://mcp.anakin.io/mcp",
        auth_type: "oauth2",
        oauth_scopes: Some("anakin:tools offline_access"),
        logo: logos::ANAKIN,
        tool_count: 22,
    },
    BuiltinMcp {
        slug: "zoma",
        display_name: "Zoma External",
        description: "Run ad campaigns on Meta, Google and X from your agents: campaigns, audiences, budgets, reporting and A/B and lift experiments.",
        url: "https://api.agentweb.pro/api/meta-toolkit/mcp",
        auth_type: "oauth2",
        oauth_scopes: None,
        logo: logos::ZOMA,
        tool_count: 45,
    },
    BuiltinMcp {
        slug: "github",
        display_name: "GitHub External",
        description: "Read repositories, issues and pull requests, and search code on GitHub. Each user enters their own personal access token.",
        url: "https://api.githubcopilot.com/mcp/",
        auth_type: "bearer",
        oauth_scopes: None,
        logo: logos::GITHUB,
        tool_count: 46,
    },
    BuiltinMcp {
        slug: "firecrawl",
        display_name: "Firecrawl External",
        description: "Gives AI agents live web data: search the web (including code, government and research sources), scrape any page into clean markdown or structured data, and parse uploaded files. With your own API key it can also crawl whole sites, map all URLs on a site, interact with pages, and run multi-source research that returns structured results.",
        url: "https://mcp.firecrawl.dev/v2/mcp",
        auth_type: "bearer",
        oauth_scopes: None,
        logo: logos::FIRECRAWL,
        tool_count: 35,
    },
];

/// The built-in whose URL is `url`, ignoring case and a trailing slash.
pub fn for_url(url: &str) -> Option<&'static BuiltinMcp> {
    let wanted = normalize(url);
    BUILTIN_MCP.iter().find(|b| normalize(b.url) == wanted)
}

fn normalize(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::connectors::{MAX_DESCRIPTION_CHARS, MAX_DISPLAY_NAME_CHARS};

    #[test]
    fn slugs_and_urls_are_unique() {
        let slugs: HashSet<_> = BUILTIN_MCP.iter().map(|b| b.slug).collect();
        let urls: HashSet<_> = BUILTIN_MCP.iter().map(|b| normalize(b.url)).collect();
        assert_eq!(slugs.len(), BUILTIN_MCP.len());
        assert_eq!(urls.len(), BUILTIN_MCP.len());
    }

    #[test]
    fn entries_are_well_formed() {
        for b in BUILTIN_MCP {
            assert!(b.url.starts_with("https://"), "{} must be https", b.slug);
            assert!(
                matches!(b.auth_type, "none" | "bearer" | "oauth2"),
                "{} has an unknown auth_type",
                b.slug
            );
            assert!(
                b.slug
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
                "{} is not a lowercase slug",
                b.slug
            );
            assert!(
                b.display_name.ends_with(" External"),
                "{} display name must end in ' External'",
                b.slug
            );
            assert!(b.display_name.chars().count() <= MAX_DISPLAY_NAME_CHARS);
            assert!(!b.description.is_empty());
            assert!(b.description.chars().count() <= MAX_DESCRIPTION_CHARS);
        }
    }

    #[test]
    fn for_url_ignores_case_and_trailing_slash() {
        assert_eq!(
            for_url("https://MCP.linear.app/mcp/").unwrap().slug,
            "linear"
        );
        assert_eq!(
            for_url("https://api.githubcopilot.com/mcp").unwrap().slug,
            "github"
        );
        assert!(for_url("https://example.com/mcp").is_none());
    }

    #[test]
    fn an_entry_that_names_scopes_asks_for_a_refresh_token() {
        let named: Vec<_> = BUILTIN_MCP
            .iter()
            .filter(|b| b.oauth_scopes.is_some())
            .collect();
        assert!(!named.is_empty());
        for b in named {
            assert_eq!(
                b.auth_type, "oauth2",
                "{} names scopes but is not oauth2",
                b.slug
            );
            let scopes = b.oauth_scopes.unwrap();
            assert!(
                scopes.split_whitespace().any(|s| s == "offline_access"),
                "{} would get a sign-in that cannot be refreshed",
                b.slug
            );
        }
    }

    #[test]
    fn every_entry_has_its_own_logo_from_the_shared_table() {
        for b in BUILTIN_MCP {
            assert_eq!(logos::for_name(b.slug), Some(b.logo), "{} logo", b.slug);
        }
        let distinct: HashSet<_> = BUILTIN_MCP.iter().map(|b| b.logo).collect();
        assert_eq!(
            distinct.len(),
            BUILTIN_MCP.len(),
            "two entries share a logo"
        );
    }
}

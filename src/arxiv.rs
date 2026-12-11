//! Search arXiv and retrieve paper metadata, abstracts, and available HTML text.

use regex::Regex;
use reqwest::blocking::Client;
use std::io::Read;
use std::time::Duration;

const ARXIV_USER_AGENT: &str = "ASI-Code/0.3 (arXiv research tool)";
const MAX_RESULTS: usize = 20;
const MAX_PAPER_CHARS: usize = 30_000;
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Paper {
    id: String,
    title: String,
    authors: Vec<String>,
    published: String,
    categories: Vec<String>,
    abstract_text: String,
    pdf_url: String,
}

pub fn search(query: &str, max_results: usize) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("arXiv search query is empty".to_string());
    }

    let max_results = max_results.clamp(1, MAX_RESULTS);
    let search_expression = search_expression(query);
    let url = format!(
        "https://export.arxiv.org/api/query?search_query={}&start=0&max_results={}",
        url_encode(&search_expression),
        max_results
    );
    let body = request_text(&url)?;
    let papers = parse_feed(&body)?;
    if papers.is_empty() {
        return Ok(format!("No arXiv papers found for {:?}", query));
    }

    let mut output = Vec::new();
    for (index, paper) in papers.iter().enumerate() {
        output.push(format!(
            "{}. {}\n  arXiv: {}\n  Authors: {}\n  Published: {}\n  Categories: {}\n  Abstract: {}",
            index + 1,
            paper.title,
            paper.id,
            if paper.authors.is_empty() {
                "Unknown".to_string()
            } else {
                paper.authors.join(", ")
            },
            paper.published,
            if paper.categories.is_empty() {
                "Unknown".to_string()
            } else {
                paper.categories.join(", ")
            },
            paper.abstract_text
        ));
    }
    Ok(output.join("\n\n"))
}

pub fn fetch(paper_id: &str) -> Result<String, String> {
    let paper_id = normalize_paper_id(paper_id)?;
    let api_url = format!(
        "https://export.arxiv.org/api/query?id_list={}",
        url_encode(&paper_id)
    );
    let body = request_text(&api_url)?;
    let papers = parse_feed(&body)?;
    let Some(paper) = papers.first() else {
        return Err(format!("arXiv paper {:?} was not found", paper_id));
    };

    let mut output = format!(
        "Title: {}\nAuthors: {}\nPublished: {}\nCategories: {}\narXiv: {}\nPDF: {}\n\nAbstract:\n{}",
        paper.title,
        if paper.authors.is_empty() {
            "Unknown".to_string()
        } else {
            paper.authors.join(", ")
        },
        paper.published,
        if paper.categories.is_empty() {
            "Unknown".to_string()
        } else {
            paper.categories.join(", ")
        },
        paper.id,
        paper.pdf_url,
        paper.abstract_text
    );

    let html_url = format!("https://arxiv.org/html/{}", url_encode(&paper_id));
    match request_text(&html_url) {
        Ok(html) => {
            if let Some(text) = extract_html_text(&html) {
                output.push_str("\n\nPaper text (HTML):\n");
                output.push_str(&truncate_chars(&text, MAX_PAPER_CHARS));
            } else {
                output.push_str(
                    "\n\nFull HTML text was available, but no readable paper body could be extracted.",
                );
            }
        }
        Err(error) => output.push_str(&format!(
            "\n\nFull HTML text is not available ({}); use the PDF link for the full paper.",
            error
        )),
    }
    Ok(output)
}

fn request_text(url: &str) -> Result<String, String> {
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(ARXIV_USER_AGENT)
        .build()
        .map_err(|error| format!("arXiv HTTP client: {}", error))?;
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("arXiv request failed: {}", error))?
        .error_for_status()
        .map_err(|error| format!("arXiv request returned an error: {}", error))?;
    let mut body = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("could not read arXiv response: {}", error))?;
    if body.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(format!(
            "arXiv response exceeded the {} byte limit",
            MAX_RESPONSE_BYTES
        ));
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn parse_feed(xml: &str) -> Result<Vec<Paper>, String> {
    let entry_re = Regex::new(r"(?s)<entry(?:\s[^>]*)?>(.*?)</entry>")
        .map_err(|error| format!("arXiv feed parser: {}", error))?;
    let mut papers = Vec::new();
    for entry in entry_re.captures_iter(xml) {
        let body = entry.get(1).map(|capture| capture.as_str()).unwrap_or("");
        let id = xml_tag(body, "id").unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let link_re = Regex::new(r#"(?is)<link\b[^>]*>"#)
            .map_err(|error| format!("arXiv link parser: {}", error))?;
        let href_re = Regex::new(r#"(?i)\bhref=["']([^"']+)["']"#)
            .map_err(|error| format!("arXiv link parser: {}", error))?;
        let title_re = Regex::new(r#"(?i)\btitle=["']pdf["']"#)
            .map_err(|error| format!("arXiv link parser: {}", error))?;
        let pdf_url = link_re
            .find_iter(body)
            .find(|tag| title_re.is_match(tag.as_str()))
            .and_then(|tag| href_re.captures(tag.as_str()))
            .and_then(|capture| capture.get(1).map(|value| xml_unescape(value.as_str())))
            .unwrap_or_else(|| {
                format!(
                    "https://arxiv.org/pdf/{}",
                    id.rsplit('/').next().unwrap_or(&id)
                )
            });
        let authors = Regex::new(r"(?s)<author(?:\s[^>]*)?>(.*?)</author>")
            .map_err(|error| format!("arXiv author parser: {}", error))?
            .captures_iter(body)
            .filter_map(|capture| {
                capture
                    .get(1)
                    .and_then(|author| xml_tag(author.as_str(), "name"))
            })
            .collect();
        let categories = Regex::new(r#"(?s)<category\b[^>]*\bterm=["']([^"']+)["'][^>]*/?>"#)
            .map_err(|error| format!("arXiv category parser: {}", error))?
            .captures_iter(body)
            .filter_map(|capture| capture.get(1).map(|term| xml_unescape(term.as_str())))
            .collect();
        papers.push(Paper {
            id: id.clone(),
            title: xml_tag(body, "title").unwrap_or_default(),
            authors,
            published: xml_tag(body, "published").unwrap_or_default(),
            categories,
            abstract_text: xml_tag(body, "summary").unwrap_or_default(),
            pdf_url,
        });
    }
    Ok(papers)
}

fn xml_tag(xml: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r"(?s)<{}\b[^>]*>(.*?)</{}>",
        regex::escape(name),
        regex::escape(name)
    );
    let regex = Regex::new(&pattern).ok()?;
    regex
        .captures(xml)
        .and_then(|capture| capture.get(1))
        .map(|value| xml_unescape(value.as_str()))
}

fn xml_unescape(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#10;", "\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_paper_id(input: &str) -> Result<String, String> {
    let mut value = input.trim().trim_end_matches('/').to_string();
    for prefix in [
        "https://arxiv.org/abs/",
        "http://arxiv.org/abs/",
        "https://arxiv.org/pdf/",
        "http://arxiv.org/pdf/",
    ] {
        if let Some(id) = value.strip_prefix(prefix) {
            value = id.to_string();
            break;
        }
    }
    if value.ends_with(".pdf") {
        value.truncate(value.len() - 4);
    }
    let valid_chars = value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '/' | '-'));
    let slash_count = value.chars().filter(|ch| *ch == '/').count();
    if value.is_empty()
        || value.len() > 64
        || !valid_chars
        || value.starts_with('/')
        || value.ends_with('/')
        || value.contains("..")
        || slash_count > 1
        || !value.chars().any(|ch| ch.is_ascii_digit())
    {
        return Err(format!("invalid arXiv paper ID or URL: {:?}", input));
    }
    Ok(value)
}

fn url_encode(input: &str) -> String {
    let mut output = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{:02X}", byte)),
        }
    }
    output
}

fn search_expression(query: &str) -> String {
    if query.contains(':') {
        query.to_string()
    } else {
        format!("all:{}", query)
    }
}

fn extract_html_text(html: &str) -> Option<String> {
    let body_re = Regex::new(r"(?is)<body\b[^>]*>(.*?)</body>").ok()?;
    let body = body_re
        .captures(html)
        .and_then(|capture| capture.get(1))
        .map(|capture| capture.as_str())
        .unwrap_or(html);
    let ignored_re = Regex::new(
        r"(?is)<(?:script|style|nav|header|footer)\b[^>]*>.*?</(?:script|style|nav|header|footer)>",
    )
    .ok()?;
    let without_ignored = ignored_re.replace_all(body, " ");
    let tag_re = Regex::new(r"(?s)<[^>]*>").ok()?;
    let text = tag_re.replace_all(&without_ignored, " ");
    let decoded = xml_unescape(&text);
    let normalized = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let mut output = input.chars().take(max_chars).collect::<String>();
    output.push_str("\n[paper text truncated]");
    output
}

#[cfg(test)]
mod tests {
    use super::{extract_html_text, normalize_paper_id, parse_feed, search_expression, url_encode};

    const FEED: &str = r#"
<feed>
  <entry>
    <id>https://arxiv.org/abs/2401.12345v2</id>
    <updated>2024-01-30T12:00:00Z</updated>
    <published>2024-01-20T12:00:00Z</published>
    <title>  A &amp; B: Research  </title>
    <summary>First line
      second &lt;line&gt;.</summary>
    <author><name>Alice Example</name></author>
    <author><name>Bob Researcher</name></author>
    <category term="cs.AI"/>
    <link href="https://arxiv.org/pdf/2401.12345v2" title="pdf" type="application/pdf"/>
  </entry>
</feed>"#;

    #[test]
    fn parses_arxiv_feed_metadata_and_entities() {
        let papers = parse_feed(FEED).unwrap();
        assert_eq!(papers.len(), 1);
        assert_eq!(papers[0].title, "A & B: Research");
        assert_eq!(papers[0].abstract_text, "First line second <line>.");
        assert_eq!(papers[0].authors, ["Alice Example", "Bob Researcher"]);
        assert_eq!(papers[0].categories, ["cs.AI"]);
        assert_eq!(papers[0].pdf_url, "https://arxiv.org/pdf/2401.12345v2");
    }

    #[test]
    fn normalizes_supported_arxiv_ids_and_rejects_urls_with_other_hosts() {
        assert_eq!(
            normalize_paper_id("https://arxiv.org/abs/2401.12345v2").unwrap(),
            "2401.12345v2"
        );
        assert_eq!(
            normalize_paper_id("hep-th/9901001").unwrap(),
            "hep-th/9901001"
        );
        assert!(normalize_paper_id("https://example.com/2401.12345").is_err());
        assert!(normalize_paper_id("../secret").is_err());
    }

    #[test]
    fn url_encoding_handles_spaces_and_utf8() {
        assert_eq!(url_encode("machine learning"), "machine%20learning");
        assert_eq!(url_encode("\u{4E2D}\u{6587}"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn search_expression_preserves_arxiv_field_syntax() {
        assert_eq!(
            search_expression("machine learning"),
            "all:machine learning"
        );
        assert_eq!(
            search_expression("cat:cs.AI AND ti:agents"),
            "cat:cs.AI AND ti:agents"
        );
    }

    #[test]
    fn extracts_readable_text_from_html() {
        let text = extract_html_text(
            "<html><body><nav>Menu</nav><main><h1>Title</h1><p>A &amp; B.</p></main></body></html>",
        )
        .unwrap();
        assert_eq!(text, "Title A & B.");
    }
}

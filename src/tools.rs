use plugin_toolkit::prelude::*;

use crate::api::{Book, CatalogEntry, Cw};
use crate::endpoint_db;

pub async fn connect(name: &str) -> Result<Cw> {
    let password = plugin_toolkit::secrets::resolve_scoped("calibre-web", name, "password")?;
    let row = endpoint_db::require(name)?;
    let mut tried = Vec::new();
    for base_url in row
        .routes
        .iter()
        .filter(|r| r.enabled)
        .filter_map(|r| r.base_url())
    {
        let cw = Cw::new(&base_url, &row.username, password.expose_secret())?;
        match cw.catalog("books").await {
            Ok(_) => return Ok(cw),
            Err(e) => tried.push(format!("{e:#}")),
        }
    }
    bail!(
        "endpoint '{name}' has no route serving a Calibre-Web OPDS catalog: {}",
        tried.join("; ")
    )
}

#[orca_struct(args)]
pub struct EndpointArgs {
    #[orca(description = "Registered calibre-web endpoint name.")]
    #[arg(long)]
    pub name: String,
}

#[orca_struct(args)]
pub struct ListArgs {
    #[orca(description = "Registered calibre-web endpoint name.")]
    #[arg(long)]
    pub name: String,
    #[orca(description = "Catalog offset to start at; pass the previous page's `next_offset`.")]
    #[arg(long)]
    pub offset: Option<usize>,
    #[orca(description = "Entries per page. Default 500, max 2000.")]
    #[arg(long)]
    pub limit: Option<usize>,
}

pub const LIST_DEFAULT: usize = 500;
pub const LIST_MAX: usize = 2000;

pub fn list_limit(limit: Option<usize>) -> Result<usize> {
    match limit.unwrap_or(LIST_DEFAULT) {
        0 => bail!("limit must be at least 1"),
        n if n > LIST_MAX => bail!("limit {n} exceeds the maximum of {LIST_MAX}"),
        n => Ok(n),
    }
}

#[orca_struct]
#[derive(Debug, Clone, PartialEq)]
pub struct BookPage {
    pub books: Vec<Book>,
    pub next_offset: Option<usize>,
}

#[orca_struct]
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogPage {
    pub entries: Vec<CatalogEntry>,
    pub next_offset: Option<usize>,
}

#[orca_tool(
    id = "01a267f5-25bb-7dcd-89ed-0adb8d92f9a0",
    domain = "calibre-web",
    verb = "books.list",
    role = "read",
    description = "List one page of books with title, authors, series + index, formats, languages and publication date, read from the OPDS catalog (the \"All\" books feed advertised under `/opds/books`). Follow `next_offset` until it is null. Books whose OPDS entry has no series (Calibre-Web-Automated) take series and index from `/ajax/listbooks` over a web-UI session logged in with the endpoint's credentials. This is the owned-ebook inventory for ebook and audiobook parity."
)]
async fn calibre_web_books_list(args: ListArgs, _ctx: &ToolCtx) -> Result<BookPage> {
    let limit = list_limit(args.limit)?;
    let page = connect(&args.name)
        .await?
        .books_page(args.offset.unwrap_or(0), limit)
        .await?;
    Ok(BookPage {
        books: page.books,
        next_offset: page.next_offset,
    })
}

#[orca_tool(
    id = "01a267f5-25bb-740d-bdac-ff9b064dbce7",
    domain = "calibre-web",
    verb = "series.list",
    role = "read",
    description = "List one page of series from the OPDS catalog (the \"All\" series feed advertised under `/opds/series`). Follow `next_offset` until it is null."
)]
async fn calibre_web_series_list(args: ListArgs, _ctx: &ToolCtx) -> Result<CatalogPage> {
    let limit = list_limit(args.limit)?;
    let page = connect(&args.name)
        .await?
        .series_page(args.offset.unwrap_or(0), limit)
        .await?;
    Ok(CatalogPage {
        entries: page.entries,
        next_offset: page.next_offset,
    })
}

#[orca_tool(
    id = "01a267f5-25bb-7f44-9ab0-dabb8d53ee62",
    domain = "calibre-web",
    verb = "authors.list",
    role = "read",
    description = "List one page of authors from the OPDS catalog (the \"All\" authors feed advertised under `/opds/author`). Follow `next_offset` until it is null."
)]
async fn calibre_web_authors_list(args: ListArgs, _ctx: &ToolCtx) -> Result<CatalogPage> {
    let limit = list_limit(args.limit)?;
    let page = connect(&args.name)
        .await?
        .authors_page(args.offset.unwrap_or(0), limit)
        .await?;
    Ok(CatalogPage {
        entries: page.entries,
        next_offset: page.next_offset,
    })
}

#[orca_struct]
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshReport {
    pub refreshed: bool,
}

#[orca_tool(
    id = "01a267f5-25bb-770c-bf33-a420990b98f5",
    description = "Reload the Calibre library after metadata.db changed underneath calibre-web (`GET /reconnect`). Needs calibre-web started with `-r` or `CALIBRE_RECONNECT=1`, which opens an unauthenticated, CSRF-free route: enable it only behind the LAN/Caddy boundary, or block `/reconnect` at the proxy except for orca.",
    domain = "calibre-web",
    verb = "library.refresh",
    role = "admin",
    execute_gated = true
)]
async fn calibre_web_library_refresh(args: EndpointArgs, _ctx: &ToolCtx) -> Result<RefreshReport> {
    connect(&args.name).await?.reconnect().await?;
    Ok(RefreshReport { refreshed: true })
}

#[cfg(test)]
mod tests {
    #[test]
    fn tools_declare_roles_and_gating() {
        let role = |n: &str| {
            plugin_toolkit::tool_registry::registered_tools()
                .iter()
                .find(|t| t.name() == n)
                .map(|t| t.required_role())
        };
        for n in [
            "calibre-web.books.list",
            "calibre-web.series.list",
            "calibre-web.authors.list",
        ] {
            assert_eq!(role(n), Some("read"), "{n}");
        }
        assert_eq!(role("calibre-web.library.refresh"), Some("admin"));
        let gated = plugin_toolkit::tool_registry::registered_tools()
            .iter()
            .filter(|t| t.execute_gated())
            .map(|t| t.name())
            .collect::<Vec<_>>();
        assert!(gated.contains(&"calibre-web.library.refresh"));
        assert!(!gated.contains(&"calibre-web.books.list"));
    }

    #[test]
    fn list_limit_defaults_and_caps() {
        use super::*;
        assert_eq!(list_limit(None).unwrap(), LIST_DEFAULT);
        assert_eq!(list_limit(Some(LIST_MAX)).unwrap(), LIST_MAX);
        assert!(list_limit(Some(LIST_MAX + 1)).is_err());
        assert!(list_limit(Some(0)).is_err());
    }
}

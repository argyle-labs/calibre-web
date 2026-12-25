use std::collections::BTreeMap;

use plugin_toolkit::media::{
    Collection, CollectionKind, CollectionQuery, DedupeRequest, LibraryEntry, LibraryState,
    MaintenanceChange, MaintenanceReport, MediaError, MediaIdentity, MediaItem, MediaMutation,
    MediaUnit, Metadata, MetadataSet, RescanTarget, Scope,
};

use crate::api::{Book, Cw};
use crate::to_unit;

pub(crate) fn transport(e: plugin_toolkit::anyhow::Error) -> MediaError {
    MediaError::Transport(format!("{e:#}"))
}

async fn books(cw: &Cw) -> Result<Vec<Book>, MediaError> {
    cw.books().await.map_err(transport)
}

pub(crate) async fn list(cw: &Cw) -> Result<Vec<MediaItem>, MediaError> {
    Ok(books(cw)
        .await?
        .into_iter()
        .filter(|b| !b.title.is_empty())
        .map(|b| MediaItem {
            id: b.id.map_or(b.uuid, |id| id.to_string()),
            title: b.title,
            status: None,
            path: None,
        })
        .collect())
}

pub(crate) async fn units(cw: &Cw) -> Result<Vec<MediaUnit>, MediaError> {
    Ok(books(cw)
        .await?
        .iter()
        .filter_map(|b| to_unit(cw.base_url(), b))
        .collect())
}

/// Calibre-Web reads Calibre's `metadata.db` and has no per-item or per-path
/// scan, so every scope reloads the database connection — no filesystem walk.
pub(crate) fn scope_label(scope: &Scope) -> Result<String, MediaError> {
    Ok(match scope {
        Scope::All => "the whole library".into(),
        Scope::Library(_) => {
            return Err(MediaError::NotFound(
                "calibre-web serves a single library".into(),
            ))
        }
        Scope::Item(id) => format!("'{}'", id.title),
        Scope::Path(p) => format!("path {p}"),
    })
}

pub(crate) fn rescan_label(target: &RescanTarget) -> Result<String, MediaError> {
    if !target.is_addressable() {
        return Err(MediaError::Other("rescan target names no item".into()));
    }
    Ok(target
        .new_path
        .as_deref()
        .or(target.old_path.as_deref())
        .or(target.title.as_deref())
        .unwrap_or("the changed item")
        .to_string())
}

pub(crate) fn would_reload(what: &str) -> MediaMutation {
    MediaMutation {
        ok: true,
        message: Some(format!("would reload the Calibre database for {what}")),
    }
}

pub(crate) async fn reload(cw: &Cw, what: &str) -> Result<MediaMutation, MediaError> {
    cw.reload_library().await.map_err(transport)?;
    Ok(MediaMutation {
        ok: true,
        message: Some(format!("reloaded the Calibre database for {what}")),
    })
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Title, narrowed by series/sequence and year when the caller supplies them;
/// the OPDS catalog exposes no external ids to match on.
fn matches(identity: &MediaIdentity, base_url: &str, book: &Book) -> bool {
    let Some(unit) = to_unit(base_url, book) else {
        return false;
    };
    let got = &unit.identity;
    if !same_name(&identity.title, &got.title) {
        return false;
    }
    if identity.year.is_some() && got.year.is_some() && identity.year != got.year {
        return false;
    }
    match (&identity.series, &got.series) {
        (Some(want), Some(have)) => {
            same_name(&want.name, &have.name)
                && (want.sequence.is_none() || want.sequence == have.sequence)
        }
        (Some(_), None) => false,
        _ => true,
    }
}

fn resolve<'a>(
    identity: &MediaIdentity,
    base_url: &str,
    books: &'a [Book],
) -> Result<&'a Book, MediaError> {
    let mut hits = books.iter().filter(|b| matches(identity, base_url, b));
    let first = hits
        .next()
        .ok_or_else(|| MediaError::NotFound(format!("no book matches '{}'", identity.title)))?;
    if hits.next().is_some() {
        return Err(MediaError::Other(format!(
            "'{}' matches several books; add series or year to disambiguate",
            identity.title
        )));
    }
    Ok(first)
}

fn sequence(i: &MediaIdentity) -> f64 {
    i.series
        .as_ref()
        .and_then(|r| r.sequence.as_deref())
        .and_then(|q| q.parse::<f64>().ok())
        .unwrap_or(f64::INFINITY)
}

pub(crate) async fn collection_get(
    cw: &Cw,
    query: &CollectionQuery,
) -> Result<Vec<Collection>, MediaError> {
    if query.kind.is_some_and(|k| k != CollectionKind::Series) {
        return Ok(Vec::new());
    }
    let units = units(cw).await?;
    let series = cw.series().await.map_err(transport)?;
    let out: Vec<Collection> = series
        .into_iter()
        .filter(|s| query.id.as_deref().is_none_or(|id| id == s.id.to_string()))
        .map(|s| {
            let mut items: Vec<MediaIdentity> = units
                .iter()
                .map(|u| &u.identity)
                .filter(|i| {
                    i.series
                        .as_ref()
                        .is_some_and(|r| same_name(&r.name, &s.name))
                })
                .cloned()
                .collect();
            items.sort_by(|a, b| sequence(a).total_cmp(&sequence(b)));
            Collection {
                id: s.id.to_string(),
                name: s.name,
                kind: CollectionKind::Series,
                items,
            }
        })
        .collect();
    match &query.id {
        Some(id) if out.is_empty() => Err(MediaError::NotFound(format!("series {id}"))),
        _ => Ok(out),
    }
}

/// Generic metadata keys -> `/ajax/editbooks/<param>` fields.
fn edit_field(key: &str) -> Option<&'static str> {
    Some(match key {
        "title" => "title",
        "sort_title" | "sort" => "sort",
        "authors" => "authors",
        "author_sort" => "author_sort",
        "series" => "series",
        "series_index" => "series_index",
        "tags" => "tags",
        "publishers" | "publisher" => "publishers",
        "languages" | "language" => "languages",
        "summary" | "comments" => "comments",
        _ => return None,
    })
}

fn metadata_fields(book: &Book) -> BTreeMap<String, String> {
    let formats: Vec<String> = book
        .formats
        .iter()
        .map(|f| f.to_ascii_lowercase())
        .collect();
    [
        ("title", book.title.clone()),
        ("authors", book.authors.join(" & ")),
        ("series", book.series.clone().unwrap_or_default()),
        (
            "series_index",
            book.series_index.clone().unwrap_or_default(),
        ),
        ("languages", book.languages.join(", ")),
        ("published", book.published.clone().unwrap_or_default()),
        ("formats", formats.join(", ")),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

pub(crate) async fn metadata_get(
    cw: &Cw,
    identity: &MediaIdentity,
) -> Result<Metadata, MediaError> {
    let books = books(cw).await?;
    let book = resolve(identity, cw.base_url(), &books)?;
    Ok(Metadata {
        identity: to_unit(cw.base_url(), book)
            .map(|u| u.identity)
            .unwrap_or_else(|| identity.clone()),
        fields: metadata_fields(book),
    })
}

pub(crate) async fn metadata_set(cw: &Cw, req: &MetadataSet) -> Result<MediaMutation, MediaError> {
    let edits = req
        .metadata
        .fields
        .iter()
        .map(|(k, v)| {
            edit_field(k)
                .map(|f| (f, v.as_str()))
                .ok_or_else(|| MediaError::Other(format!("calibre-web cannot edit '{k}'")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let books = books(cw).await?;
    let book = resolve(&req.metadata.identity, cw.base_url(), &books)?;
    let id = book
        .id
        .ok_or_else(|| MediaError::Other(format!("'{}' has no book id", book.title)))?;
    let fields = edits.iter().map(|(f, _)| *f).collect::<Vec<_>>().join(", ");
    if req.dry_run {
        return Ok(MediaMutation {
            ok: true,
            message: Some(format!("would set {fields} on book {id}")),
        });
    }
    for (field, value) in edits {
        cw.edit_field(id, field, value).await.map_err(transport)?;
    }
    Ok(MediaMutation {
        ok: true,
        message: Some(format!("set {fields} on book {id}")),
    })
}

fn no_paths(scope: &Scope) -> Result<(), MediaError> {
    if let Scope::Path(_) = scope {
        return Err(MediaError::Other(
            "calibre-web does not expose file paths".into(),
        ));
    }
    scope_label(scope).map(drop)
}

async fn books_in(cw: &Cw, scope: &Scope) -> Result<Vec<Book>, MediaError> {
    no_paths(scope)?;
    let books = books(cw).await?;
    Ok(match scope {
        Scope::Item(i) => books
            .into_iter()
            .filter(|b| matches(i, cw.base_url(), b))
            .collect(),
        _ => books,
    })
}

pub(crate) async fn library_state(cw: &Cw, scope: &Scope) -> Result<LibraryState, MediaError> {
    let items: Vec<LibraryEntry> = books_in(cw, scope)
        .await?
        .iter()
        .filter_map(|b| {
            Some(LibraryEntry {
                identity: to_unit(cw.base_url(), b)?.identity,
                id: b.id.map(|id| id.to_string()),
                editions: b.formats.iter().map(|f| f.to_ascii_lowercase()).collect(),
            })
        })
        .collect();
    Ok(LibraryState {
        item_count: items.len() as u64,
        items,
    })
}

/// Groups copies sharing title + authors; keeps the copy with the most
/// formats, then the lowest (oldest) id. Returns `(keep, drop, title)`.
fn dedupe_plan(books: &[Book]) -> Vec<(u64, Vec<u64>, String)> {
    let mut groups: BTreeMap<(String, Vec<String>), Vec<&Book>> = BTreeMap::new();
    for b in books
        .iter()
        .filter(|b| b.id.is_some() && !b.title.is_empty())
    {
        let mut authors: Vec<String> = b.authors.iter().map(|a| a.trim().to_lowercase()).collect();
        authors.sort();
        groups
            .entry((b.title.trim().to_lowercase(), authors))
            .or_default()
            .push(b);
    }
    groups
        .into_values()
        .filter(|g| g.len() > 1)
        .map(|mut g| {
            g.sort_by_key(|b| (std::cmp::Reverse(b.formats.len()), b.id));
            let drop = g[1..].iter().filter_map(|b| b.id).collect();
            (g[0].id.unwrap_or_default(), drop, g[0].title.clone())
        })
        .collect()
}

pub(crate) async fn dedupe(cw: &Cw, req: &DedupeRequest) -> Result<MaintenanceReport, MediaError> {
    let mut changes = Vec::new();
    for (keep, drop, title) in dedupe_plan(&books_in(cw, &req.scope).await?) {
        for id in drop {
            if !req.dry_run {
                cw.delete_book(id).await.map_err(transport)?;
            }
            changes.push(MaintenanceChange {
                identity: Some(MediaIdentity {
                    title: title.clone(),
                    year: None,
                    external_ids: Vec::new(),
                    series: None,
                }),
                action: "delete".into(),
                detail: Some(format!("book {id} duplicates book {keep}")),
            });
        }
    }
    Ok(MaintenanceReport {
        applied: !req.dry_run,
        changes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_toolkit::media::{RescanTarget, SeriesRef};
    use plugin_toolkit::serde_json::{self, json};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        csrf: Option<String>,
        body: String,
    }

    type Reply = (u16, Vec<(String, String)>, String);

    fn nav(entries: &[(&str, &str)]) -> String {
        let e: String = entries
            .iter()
            .map(|(t, h)| {
                format!(r#"<entry><title>{t}</title><id>{h}</id><link href="{h}"/></entry>"#)
            })
            .collect();
        format!(r#"<feed xmlns="http://www.w3.org/2005/Atom">{e}</feed>"#)
    }

    fn entry(id: u64, title: &str, author: &str, series: &str, formats: &[&str]) -> String {
        let links: String = formats
            .iter()
            .map(|f| {
                format!(
                    r#"<link rel="http://opds-spec.org/acquisition" href="/opds/download/{id}/{f}/" title="{}"/>"#,
                    f.to_uppercase()
                )
            })
            .collect();
        format!(
            r#"<entry><title>{title}</title><id>urn:uuid:u{id}</id><author><name>{author}</name></author>
            <content type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml">SERIES: {series}<br/></div></content>{links}</entry>"#
        )
    }

    fn library() -> String {
        let e = [
            entry(1, "Mistborn", "B. Sanderson", "Mistborn [1]", &["epub"]),
            entry(
                2,
                "The Well of Ascension",
                "B. Sanderson",
                "Mistborn [2]",
                &["epub"],
            ),
            entry(
                3,
                "Mistborn",
                "b. sanderson",
                "Mistborn [1]",
                &["epub", "azw3"],
            ),
            entry(4, "Dune", "F. Herbert", "Dune [1]", &["pdf"]),
        ]
        .concat();
        format!(r#"<feed xmlns="http://www.w3.org/2005/Atom">{e}</feed>"#)
    }

    fn server(extra: impl Fn(&Seen) -> Option<Reply> + 'static) -> impl Fn(&Seen) -> Reply {
        move |s| {
            if let Some(r) = extra(s) {
                return r;
            }
            let ok = |b: String| (200, vec![], b);
            match (s.method.as_str(), s.path.as_str()) {
                ("GET", "/opds") => ok(nav(&[("Books", "/opds/books"), ("Series", "/opds/series")])),
                ("GET", "/opds/books") => ok(nav(&[("All", "/opds/books/letter/00")])),
                ("GET", "/opds/series") => ok(nav(&[("All", "/opds/series/letter/00")])),
                ("GET", "/opds/books/letter/00") => ok(library()),
                ("GET", "/opds/series/letter/00") => ok(
                    r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>Mistborn</title><id>/opds/series/5</id></entry><entry><title>Dune</title><id>/opds/series/6</id></entry></feed>"#.into(),
                ),
                ("GET", "/login") => (
                    200,
                    vec![("set-cookie".into(), "session=anon; Path=/".into())],
                    r#"<input type="hidden" name="csrf_token" value="tok-login">"#.into(),
                ),
                ("POST", "/login") => (
                    302,
                    vec![("set-cookie".into(), "session=authed; Path=/".into())],
                    String::new(),
                ),
                ("GET", "/") => ok(r#"<input type="hidden" name="csrf_token" value="tok-page">"#.into()),
                ("POST", _) => ok(r#"{"type": "success"}"#.into()),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn serve<T>(
        route: impl Fn(&Seen) -> Reply + 'static,
        body: impl FnOnce(&Cw) -> T,
    ) -> (T, Vec<Seen>) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let host = format!(
            "m{}.test",
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let cw = Cw::new(&format!("http://{host}"), "automation", "pw").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let out = plugin_toolkit::capsink::with_cap_sink(
            Box::new(move |_: &str, req: &str| {
                let req: serde_json::Value = serde_json::from_str(req).unwrap();
                let url = req["url"].as_str().unwrap();
                let path = url[url.find(".test").unwrap() + 5..].to_string();
                let csrf = req["headers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|h| h[0].as_str().unwrap().eq_ignore_ascii_case("x-csrftoken"))
                    .map(|h| h[1].as_str().unwrap().to_string());
                let body = serde_json::from_value::<plugin_toolkit::abi::HttpRequest>(req.clone())
                    .unwrap()
                    .body;
                let s = Seen {
                    method: req["method"].as_str().unwrap().to_string(),
                    path: if path.is_empty() { "/".into() } else { path },
                    csrf,
                    body: String::from_utf8(body).unwrap(),
                };
                let (status, headers, body) = route(&s);
                log.lock().unwrap().push(s);
                Ok(serde_json::to_string(&plugin_toolkit::abi::HttpResponse {
                    status,
                    headers,
                    body: body.into_bytes(),
                })
                .unwrap())
            }),
            || body(&cw),
        );
        let seen = seen.lock().unwrap().clone();
        (out, seen)
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn posts(seen: &[Seen]) -> Vec<&Seen> {
        seen.iter()
            .filter(|s| s.method == "POST" && s.path != "/login")
            .collect()
    }

    fn ident(title: &str, series: Option<(&str, &str)>) -> MediaIdentity {
        MediaIdentity {
            title: title.into(),
            year: None,
            external_ids: Vec::new(),
            series: series.map(|(n, i)| SeriesRef {
                name: n.into(),
                sequence: Some(i.into()),
            }),
        }
    }

    #[test]
    fn list_and_units_carry_ids_and_series() {
        let ((items, units), _) = serve(server(|_| None), |cw| {
            (block(list(cw)).unwrap(), block(units(cw)).unwrap())
        });
        assert_eq!(items.len(), 4);
        assert_eq!(
            (items[1].id.as_str(), items[1].title.as_str()),
            ("2", "The Well of Ascension")
        );
        let s = units[1].identity.series.as_ref().unwrap();
        assert_eq!(
            (s.name.as_str(), s.sequence.as_deref()),
            ("Mistborn", Some("2"))
        );
    }

    #[test]
    fn library_state_filters_by_scope() {
        let (states, _) = serve(server(|_| None), |cw| {
            (
                block(library_state(cw, &Scope::All)).unwrap(),
                block(library_state(cw, &Scope::Item(ident("dune", None)))).unwrap(),
            )
        });
        assert_eq!(states.0.item_count, 4);
        assert_eq!(states.1.item_count, 1);
        assert_eq!(states.1.items[0].id.as_deref(), Some("4"));
        assert_eq!(states.1.items[0].editions, vec!["pdf"]);
        let (errs, seen) = serve(server(|_| None), |cw| {
            (
                block(library_state(cw, &Scope::Path("/books".into()))).unwrap_err(),
                block(library_state(cw, &Scope::Library("x".into()))).unwrap_err(),
            )
        });
        assert!(matches!(errs.0, MediaError::Other(_)), "{:?}", errs.0);
        assert!(matches!(errs.1, MediaError::NotFound(_)), "{:?}", errs.1);
        assert!(seen.is_empty());
    }

    #[test]
    fn series_collections_list_members_in_sequence_order() {
        let (all, _) = serve(server(|_| None), |cw| {
            block(collection_get(cw, &CollectionQuery::default())).unwrap()
        });
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].id.as_str(), all[0].kind),
            ("5", CollectionKind::Series)
        );
        let titles: Vec<_> = all[0].items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["Mistborn", "Mistborn", "The Well of Ascension"]);
        let (one, _) = serve(server(|_| None), |cw| {
            let q = CollectionQuery {
                id: Some("6".into()),
                kind: None,
            };
            block(collection_get(cw, &q)).unwrap()
        });
        assert_eq!(one[0].name, "Dune");
        let (r, seen) = serve(server(|_| None), |cw| {
            let q = CollectionQuery {
                id: None,
                kind: Some(CollectionKind::Collection),
            };
            block(collection_get(cw, &q)).unwrap()
        });
        assert!(r.is_empty() && seen.is_empty());
        let (e, _) = serve(server(|_| None), |cw| {
            let q = CollectionQuery {
                id: Some("99".into()),
                kind: None,
            };
            block(collection_get(cw, &q)).unwrap_err()
        });
        assert!(matches!(e, MediaError::NotFound(_)));
    }

    #[test]
    fn metadata_get_maps_fields_and_refuses_ambiguity() {
        let (m, _) = serve(server(|_| None), |cw| {
            block(metadata_get(cw, &ident("Dune", None))).unwrap()
        });
        assert_eq!(m.fields["authors"], "F. Herbert");
        assert_eq!(m.fields["series_index"], "1");
        assert_eq!(m.fields["formats"], "pdf");
        let (e, _) = serve(server(|_| None), |cw| {
            block(metadata_get(cw, &ident("Mistborn", None))).unwrap_err()
        });
        assert!(e.to_string().contains("several"), "{e}");
    }

    fn set(title: &str, fields: &[(&str, &str)], dry_run: bool) -> MetadataSet {
        MetadataSet {
            metadata: Metadata {
                identity: ident(title, None),
                fields: fields
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            },
            dry_run,
        }
    }

    #[test]
    fn metadata_set_edits_fields_over_an_authenticated_session() {
        let (dry, seen) = serve(server(|_| None), |cw| {
            block(metadata_set(cw, &set("Dune", &[("summary", "x")], true))).unwrap()
        });
        assert!(dry
            .message
            .unwrap()
            .contains("would set comments on book 4"));
        assert!(posts(&seen).is_empty());
        let (_, seen) = serve(server(|_| None), |cw| {
            let req = set(
                "Dune",
                &[("series_index", "1.5"), ("title", "Dune & Co")],
                false,
            );
            block(metadata_set(cw, &req)).unwrap()
        });
        let p = posts(&seen);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].path, "/ajax/editbooks/series_index");
        assert_eq!(p[0].body, "pk=4&value=1.5");
        assert_eq!(p[1].body, "pk=4&value=Dune%20%26%20Co");
        assert!(p.iter().all(|s| s.csrf.as_deref() == Some("tok-page")));
        let (e, seen) = serve(server(|_| None), |cw| {
            block(metadata_set(cw, &set("Dune", &[("rating", "5")], false))).unwrap_err()
        });
        assert!(e.to_string().contains("cannot edit 'rating'"), "{e}");
        assert!(seen.is_empty());
    }

    #[test]
    fn reload_posts_the_admin_reconnect_action() {
        let (m, seen) = serve(server(|_| None), |cw| block(reload(cw, "x")).unwrap());
        assert!(m.ok);
        let p = posts(&seen);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].path, "/shutdown");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&p[0].body).unwrap(),
            json!({"parameter": 2})
        );
        assert_eq!(p[0].csrf.as_deref(), Some("tok-page"));
        assert!(seen.iter().all(|s| s.path != "/reconnect"));
    }

    #[test]
    fn reload_without_the_admin_role_names_the_cause() {
        let (e, _) = serve(
            server(|s| (s.path == "/shutdown").then(|| (403, vec![], "Forbidden".into()))),
            |cw| block(reload(cw, "x")).unwrap_err(),
        );
        assert!(e.to_string().contains("lacks the calibre-web role"), "{e}");
    }

    #[test]
    fn a_redirected_post_retries_once_with_a_fresh_login() {
        let (e, seen) = serve(
            server(|s| (s.path == "/shutdown").then(|| (302, vec![], String::new()))),
            |cw| block(reload(cw, "x")).unwrap_err(),
        );
        assert!(e.to_string().contains("not accepted"), "{e}");
        assert_eq!(posts(&seen).len(), 2);
    }

    #[test]
    fn scan_scopes_and_rescan_targets_are_validated() {
        assert!(scope_label(&Scope::All).is_ok());
        assert!(scope_label(&Scope::Library("1".into())).is_err());
        let blank = RescanTarget {
            change: plugin_toolkit::media::PathChange::Replaced,
            external_ids: Vec::new(),
            old_path: None,
            new_path: None,
            title: Some("t".into()),
        };
        assert!(rescan_label(&blank).is_err());
        let t = RescanTarget {
            new_path: Some("/b/x.epub".into()),
            ..blank
        };
        assert_eq!(rescan_label(&t).unwrap(), "/b/x.epub");
        assert!(would_reload("x").message.unwrap().starts_with("would"));
    }

    #[test]
    fn dedupe_plans_under_dry_run_and_deletes_extras_otherwise() {
        let req = |dry_run| DedupeRequest {
            scope: Scope::All,
            dry_run,
        };
        let (plan, seen) = serve(server(|_| None), |cw| {
            block(dedupe(cw, &req(true))).unwrap()
        });
        assert!(!plan.applied);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(
            plan.changes[0].detail.as_deref(),
            Some("book 1 duplicates book 3")
        );
        assert!(posts(&seen).is_empty());
        let (done, seen) = serve(server(|_| None), |cw| {
            block(dedupe(cw, &req(false))).unwrap()
        });
        assert!(done.applied);
        let p = posts(&seen);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].path, "/ajax/delete/1");
    }
}

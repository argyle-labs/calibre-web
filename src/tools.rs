use plugin_toolkit::prelude::*;

use crate::api::Cw;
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

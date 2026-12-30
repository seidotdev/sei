//! The files that the user keeps with a project. A file on some machine is only where a version came
//! from: nothing looks there again, so what changes there is no new version until it is added.
use super::*;
use crate::interaction::invalid;
use sei_store::{BlobStore, LibraryStore, ResultStore};
use sei_types::library::kept_out;

fn named(params: &Value) -> Result<&str, SeiError> {
    (params["file"].as_str()).ok_or_else(|| invalid("file names one, such as `fil_…@2`"))
}

/// All there is, and what work in the project handed in, which goes by the same names everywhere.
pub(super) async fn list(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = project_id(params)?;
    let files = shared.store.library(id).await?;
    let mut delivered = json!(shared.store.results(id).await?);
    if let Some(all) = delivered.as_array_mut() {
        all.retain(|one| one["kind"] == "report");
    }
    Ok(json!({ "files": files, "delivered": delivered }))
}

/// Take in the next piece of a file, and keep the file once that was its last.
pub(super) async fn put(view: &View, params: &Value) -> Result<Value, SeiError> {
    let id = project_id(params)?;
    let path = params["path"].as_str().unwrap_or_default();
    if let Some(why) = kept_out(path) {
        return Err(invalid(format!("{path}: {why}")));
    }
    let whole = match attachments::gather(view, params)? {
        attachments::Come::More(so_far) => return Ok(so_far),
        attachments::Come::Whole(whole) => whole,
    };
    let (_, redactor) = approved_env(view, id, &Value::Null).await?;
    let secret = match std::str::from_utf8(&whole) {
        Ok(text) => redactor.all(text).replaced > 0,
        Err(_) => redactor.file(whole.clone()).is_none(),
    };
    if secret {
        return Err(invalid(format!(
            "{path}: there is a secret in it, or what looks like one, so it is not kept; every \
             agent there could read it"
        )));
    }
    let from: Option<String> = (params["from"].as_str())
        .map(|from| from.chars().filter(|c| !c.is_control()).take(500).collect());
    let blob = data_encoding::HEXLOWER.encode(&view.store.put(&whole).await?);
    let what = (path, from.as_deref());
    let kept =
        (view.store).add_to_library(&StoreCaller::Host, id, what, (&blob, whole.len() as i64));
    Ok(json!(kept.await?))
}

/// The next piece of one version.
pub(super) async fn read(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let file = shared
        .store
        .library_file(project_id(params)?, named(params)?);
    let file = file.await?.ok_or_else(|| {
        invalid("there is no such file in the project's library, or it was taken out or erased")
    })?;
    crate::library::piece(&shared.store, &file, params).await
}

pub(super) async fn remove(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let (id, file) = (project_id(params)?, named(params)?);
    (shared.store)
        .remove_from_library(&StoreCaller::Host, id, file)
        .await?;
    Ok(json!({ "project_id": id, "file": file, "removed": true }))
}

//! A first start without a person: the administrator and the libraries come
//! from the environment. Only an empty server takes them, and only once.
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    account,
    db::{self, By},
    library::{self, Kind, volume::paths},
};

const BY: &str = "first start";

/// The value of a variable, or what is in the file that `NAME_FILE` names, as
/// container secrets are given. An empty one counts as none.
pub(crate) fn secret(name: &str) -> Result<Option<String>> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let file = format!("{name}_FILE");
    let Some(path) = set(&file) else {
        return Ok(set(name));
    };
    ensure!(set(name).is_none(), "Set {name} or {file}, not both.");
    let text = std::fs::read_to_string(&path)
        .map_err(|error| anyhow::anyhow!("{file}: {path} cannot be read by {}: {error}", me()))?;
    let text = text.trim_end_matches(['\r', '\n']);
    ensure!(!text.is_empty(), "{file}: {path} is empty.");
    Ok(Some(text.to_owned()))
}

/// Who this process is, for a message about a folder that it may not use.
pub(crate) fn me() -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(own) = std::fs::metadata("/proc/self") {
            return format!("user {}", own.uid());
        }
    }
    "the user that runs Heya".into()
}

/// Heya keeps pictures, keys and models there, so nothing works without it.
pub(crate) fn check_data_folder() -> Result<()> {
    let root = crate::storage::dir("");
    let usable = std::fs::create_dir_all(&root).and_then(|()| tempfile::tempfile_in(&root));
    if let Err(error) = usable {
        bail!(
            "The data folder {} cannot be written by {}: {error}. Give this user the folder, or use a volume of Docker for it.",
            root.display(),
            me()
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Wanted {
    name: String,
    kind: Kind,
    folders: Vec<PathBuf>,
}

/// Reads `Films=movies:/media/Films; Music=music:/media/Music`. A name that
/// comes twice is one library with two folders.
fn libraries(text: &str) -> Result<Vec<Wanted>> {
    let mut all: Vec<Wanted> = Vec::new();
    for entry in text.split([';', '\n']).map(str::trim) {
        if entry.is_empty() {
            continue;
        }
        let parts = entry
            .split_once('=')
            .and_then(|(name, rest)| Some((name.trim(), rest.split_once(':')?)));
        let Some((name, (kind, folder))) = parts else {
            bail!(
                "HEYA_LIBRARIES: \"{entry}\" is not NAME=KIND:FOLDER, such as Films=movies:/media/Films."
            );
        };
        let kind = match kind.trim() {
            "movies" => Kind::Movies,
            "tv" => Kind::Tv,
            "anime" => Kind::Anime,
            "music" => Kind::Music,
            "books" => Kind::Books,
            "audiobooks" => Kind::Audiobooks,
            other => bail!(
                "HEYA_LIBRARIES: \"{other}\" is no kind of library. Use movies, tv, anime, music, books or audiobooks."
            ),
        };
        ensure!(
            library::valid_name(name),
            "HEYA_LIBRARIES: \"{name}\" is no name for a library."
        );
        let folder = PathBuf::from(folder.trim());
        ensure!(
            folder.is_absolute(),
            "HEYA_LIBRARIES: the folder of \"{name}\" must begin with a slash."
        );
        match all.iter_mut().find(|known| known.name == name) {
            Some(known) => {
                ensure!(
                    known.kind == kind,
                    "HEYA_LIBRARIES: \"{name}\" has two kinds. Give each library a name of its own."
                );
                known.folders.push(folder);
            }
            None => all.push(Wanted {
                name: name.to_owned(),
                kind,
                folders: vec![folder],
            }),
        }
    }
    Ok(all)
}

/// The folder as a library keeps it, once it can be listed.
async fn open(name: &str, folder: PathBuf) -> Result<paths::Prepared> {
    let shown = folder.display().to_string();
    if let Err(error) = tokio::fs::read_dir(&folder).await {
        let help = match error.kind() {
            std::io::ErrorKind::NotFound => {
                "Is it passed to the container? The path is the one inside of it."
            }
            std::io::ErrorKind::PermissionDenied => "Let this user read and enter the folder.",
            _ => "It must be a folder that can be read.",
        };
        bail!(
            "HEYA_LIBRARIES: the folder {shown} of \"{name}\" cannot be read by {}: {error}. {help}",
            me()
        );
    }
    paths::Input::Local { path: folder }
        .prepare()
        .await
        .with_context(|| format!("HEYA_LIBRARIES: the folder {shown} of \"{name}\""))
}

/// Makes what the environment names. All of it or nothing, so that a start
/// after a corrected mistake does it again.
pub(crate) async fn prepare(pool: &PgPool) -> Result<()> {
    const EMPTY: &str =
        "SELECT NOT EXISTS(SELECT FROM accounts) AND NOT EXISTS(SELECT FROM libraries)";
    if !sqlx::query_scalar::<_, bool>(EMPTY).fetch_one(pool).await? {
        return Ok(());
    }
    let name = std::env::var("HEYA_ADMIN_NAME").unwrap_or_default();
    let password = secret("HEYA_ADMIN_PASSWORD")?;
    let administrator = match (name.is_empty(), password) {
        (true, None) => None,
        (true, Some(_)) => bail!("Set HEYA_ADMIN_NAME too: HEYA_ADMIN_PASSWORD has a value."),
        (false, None) => {
            bail!(
                "Set HEYA_ADMIN_PASSWORD or HEYA_ADMIN_PASSWORD_FILE too: HEYA_ADMIN_NAME has a value."
            )
        }
        (false, Some(password)) => {
            ensure!(
                account::valid_username(&name),
                "HEYA_ADMIN_NAME: {}",
                account::USERNAME_RULE
            );
            account::validate_new_password(&password).context("HEYA_ADMIN_PASSWORD")?;
            let hash = tokio::task::spawn_blocking(move || account::hash(&password)).await??;
            Some((name, hash))
        }
    };
    let wanted = libraries(&std::env::var("HEYA_LIBRARIES").unwrap_or_default())?;
    if administrator.is_none() && wanted.is_empty() {
        return Ok(());
    }
    let mut ready = Vec::new();
    for Wanted {
        name,
        kind,
        folders,
    } in wanted
    {
        let mut paths = Vec::new();
        for folder in folders {
            paths.push(open(&name, folder).await?);
        }
        ready.push((name, kind, paths));
    }

    let mut tx = pool.begin().await?;
    // Two servers, or this and the setup page, must not both see an empty one.
    sqlx::query("LOCK TABLE accounts,libraries IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if !sqlx::query_scalar::<_, bool>(EMPTY)
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(());
    }
    if let Some((name, hash)) = &administrator {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(username,password_hash,is_admin) VALUES($1,$2,true) RETURNING id",
        )
        .bind(name)
        .bind(hash)
        .fetch_one(&mut *tx)
        .await?;
        crate::rights::set_all_libraries(&mut tx, id, true).await?;
        library::markers::online::start_enabled(&mut tx).await?;
        db::audit(&mut tx, Some(id), "account.first_administrator", id).await?;
    }
    for (name, kind, paths) in ready {
        let id = library::create(&mut tx, &name, kind, paths)
            .await
            .with_context(|| format!("HEYA_LIBRARIES: \"{name}\""))?;
        // Nobody is there to turn it on, and new files should appear.
        paths::set(&mut tx, id, None, "watch", "true").await?;
        library::audit(&mut tx, None, "library.created", "library", id).await?;
        let scan = library::Scan::asked(id, false, false);
        library::actions::request_scan(pool, &mut tx, By::CommandLine(BY), scan).await?;
        tracing::info!(library = name, "made a library from HEYA_LIBRARIES");
    }
    tx.commit().await?;
    if let Some((name, _)) = administrator {
        tracing::info!(
            name,
            "made the first administrator from the environment. HEYA_ADMIN_NAME, HEYA_ADMIN_PASSWORD and HEYA_LIBRARIES do nothing from now on"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libraries_from_one_line() {
        let all = libraries("Films=movies:/m/Films; Music=music:/m/a;\nMusic=music:/m/b;").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].name.as_str(), all[0].kind), ("Films", Kind::Movies));
        assert_eq!(all[1].folders, [PathBuf::from("/m/a"), "/m/b".into()]);
        assert!(libraries("").unwrap().is_empty());
        for (wrong, says) in [
            ("/media/Films", "is not NAME=KIND:FOLDER"),
            ("Films=film:/m", "no kind of library"),
            ("Films=movies:m", "begin with a slash"),
            ("A=tv:/a;A=anime:/b", "two kinds"),
        ] {
            let error = libraries(wrong).unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
        }
    }
}

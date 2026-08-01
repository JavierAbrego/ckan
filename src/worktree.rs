//! Todo lo que sabe hablar con git.
//!
//! FRONTERA: ningun otro modulo invoca `git`, igual que `tmux.rs` es el unico
//! que invoca tmux y `jira.rs` el unico que hace HTTP.
//!
//! Replica el patron del script `wt` del usuario, pero llamando a git
//! directamente y no al script: el binario no puede depender de que ese fichero
//! este instalado ni de la version que tenga. Lo que se copia es la CONVENCION
//! (worktree hermano del repo, rama `feat/<slug>`, partir de la rama principal
//! remota si existe), que es lo que hace que los worktrees que crea ckan
//! convivan con los que el usuario crea a mano.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Prefijo de la rama. Mismo valor por defecto que `wt` (`WT_BRANCH_PREFIX`),
/// para que las ramas que crea ckan sean indistinguibles de las que ya hay.
const BRANCH_PREFIX: &str = "feat";

/// SUPUESTO FRAGIL, aislado aqui: si `origin/HEAD` no esta configurado (pasa en
/// repos clonados con git antiguo o creados a mano, y esta MEDIDO en
/// vortextual.com, que no lo tiene), hay que adivinar la rama principal. Se
/// prueban estos nombres en orden, como hace `wt`. Cablear `main` a secas
/// romperia cualquier repo que siga usando `master`.
const MAIN_BRANCH_FALLBACKS: &[&str] = &["main", "master"];

/// Un worktree ya listo para trabajar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// La rama en la que el worktree esta DE VERDAD, que en uno reutilizado
    /// puede no ser `feat/<slug>`. Es la que se ensena y la que se guarda en el
    /// registro, porque es la que T17 usara para limpiar.
    pub branch: String,
    /// Si ya existia antes de esta llamada. El llamante lo necesita para dos
    /// cosas distintas: contarselo al usuario, y saber que NO debe borrarlo si
    /// un paso posterior falla — deshacer lo que no hemos hecho destruiria
    /// trabajo previo.
    pub reused: bool,
    /// Si la RAMA la creamos nosotros en esta llamada.
    ///
    /// Se distingue del worktree porque `git worktree remove` NO borra la rama:
    /// deshacer solo el worktree dejaria un `feat/<slug>` colgado. Y solo se
    /// borra la que hemos creado: una rama preexistente puede llevar commits del
    /// usuario, y perderlos por un fallo al abrir un pane seria mucho peor que
    /// el fallo.
    pub branch_created: bool,
}

#[derive(Debug)]
pub enum WorktreeError {
    /// No se pudo lanzar `git` (no esta instalado, o no esta en el PATH).
    GitMissing { source: String },
    /// La ruta del repo configurada en el `[[mapping]]` no es un repo de git.
    NotARepo { repo: PathBuf },
    /// La clave de la story no produce un slug utilizable.
    EmptySlug { key: String },
    /// Hay algo en la ruta destino que no es un worktree de este repo. No se
    /// toca: podria ser trabajo del usuario.
    PathOccupied { path: PathBuf },
    /// `git` respondio con error a un comando concreto.
    Git {
        /// El subcomando, para que el mensaje diga en que paso se rompio.
        what: String,
        status: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorktreeError::GitMissing { source } => write!(
                f,
                "cannot run git: {}. Install git and make sure it is on your PATH.",
                source
            ),
            WorktreeError::NotARepo { repo } => write!(
                f,
                "{} is not a git repository. Fix the repo path in the [[mapping]] block of your ckan config.",
                repo.display()
            ),
            WorktreeError::EmptySlug { key } => write!(
                f,
                "issue key \"{}\" does not produce a usable branch name. Only letters, digits, dots, dashes and underscores are kept.",
                key
            ),
            WorktreeError::PathOccupied { path } => write!(
                f,
                "{} already exists and is not a worktree of this repository. Move it out of the way, or remove it if you no longer need it.",
                path.display()
            ),
            WorktreeError::Git {
                what,
                status,
                stderr,
            } => {
                write!(f, "git {} failed", what)?;
                if let Some(c) = status {
                    write!(f, " (exit {})", c)?;
                }
                if stderr.trim().is_empty() {
                    Ok(())
                } else {
                    write!(f, ": {}", stderr.trim())
                }
            }
        }
    }
}

/// Nombre valido para rama y directorio a partir de la CLAVE de la story.
///
/// Se hace desde la key (`RM-9`) y no desde el summary a proposito: el summary
/// lleva acentos, emoji y longitud arbitraria, mientras que la key es corta,
/// unica y estable. Misma transformacion que el `slugify` de `wt`: minusculas,
/// lo que no sea `[a-z0-9._-]` pasa a guion, guiones repetidos se colapsan y no
/// quedan guiones en los extremos.
///
/// `to_lowercase` y no `to_ascii_lowercase`: la clave puede no ser ASCII si el
/// proyecto se llamo con acentos, y ahi la version ASCII dejaria la mayuscula.
pub fn slug_for_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for c in key.to_lowercase().chars() {
        // Iteramos sobre chars y no sobre bytes: un caracter multibyte tiene
        // que convertirse en UN guion, no en uno por byte.
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// La rama que le corresponde a una story.
pub fn branch_for_slug(slug: &str) -> String {
    format!("{}/{}", BRANCH_PREFIX, slug)
}

/// Ruta del worktree hermano del repo: `<padre>/<repo>-<slug>`.
pub fn path_for_slug(main_worktree: &Path, slug: &str) -> PathBuf {
    let name = main_worktree
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        // Un repo en la raiz no tiene nombre de directorio. No puede pasar en la
        // practica, pero degradar a un nombre generico es mejor que entrar en
        // panico dentro del arranque de una tarea.
        .unwrap_or_else(|| "repo".to_string());
    let parent = main_worktree.parent().unwrap_or(main_worktree);
    parent.join(format!("{}-{}", name, slug))
}

/// La rama que ensena la confirmacion para una ruta de worktree: la REAL si ese
/// worktree ya existe, y la nominal si todavia hay que crearlo.
///
/// Existe para que la vista previa salga de la misma fuente que `ensure_for_key`
/// usa al reutilizar. Ensenar `feat/<slug>` sobre un worktree que el usuario
/// dejo en otra rama seria aceptar una cosa y ejecutar otra, que es el defecto
/// que la ronda 3 ya corrigio para la RUTA.
///
/// Ante cualquier fallo de git se cae a la nominal: la confirmacion no es sitio
/// para abortar por no poder leer un dato accesorio, y `ensure_for_key` volvera
/// a preguntarlo.
pub fn branch_preview(repo: &Path, path: &Path, nominal: &str) -> String {
    match worktree_branch(repo, path) {
        Ok(Some(real)) => real,
        _ => nominal.to_string(),
    }
}

/// Crea el worktree de una story, o devuelve el que ya hubiera.
///
/// Reutilizar es deliberado y no un atajo: es el caso de RETOMAR una story que
/// ya se empezo, y borrar y rehacer perderia el trabajo sin commitear. Es lo
/// mismo que hace `wt`.
pub fn ensure_for_key(repo: &Path, key: &str) -> Result<Worktree, WorktreeError> {
    let slug = slug_for_key(key);
    if slug.is_empty() {
        return Err(WorktreeError::EmptySlug {
            key: key.to_string(),
        });
    }
    let branch = branch_for_slug(&slug);

    // La raiz del worktree PRINCIPAL, no la del actual: si el repo configurado
    // apuntara a un worktree, el nuevo se crearia anidado dentro en vez de al
    // lado. Misma correccion que hace `get_main_worktree` en `wt`.
    let main = main_worktree(repo)?;
    let path = path_for_slug(&main, &slug);

    // Si ya hay worktree ahi se reutiliza, pero con la rama en la que esta DE
    // VERDAD y no con la nominal: ver `worktree_branch`.
    if let Some(real) = worktree_branch(repo, &path)? {
        return Ok(Worktree {
            path,
            branch: real,
            reused: true,
            branch_created: false,
        });
    }
    // Existe en disco pero git no lo conoce: no es nuestro y no se toca.
    if path.exists() {
        return Err(WorktreeError::PathOccupied { path });
    }

    let path_str = path.to_string_lossy().into_owned();
    let branch_created = !branch_exists(repo, &branch)?;
    if branch_created {
        let start = start_point(repo);
        run(repo, &["worktree", "add", &path_str, "-b", &branch, &start])?;
    } else {
        // La rama ya existe (trabajo previo cuyo worktree se cerro): se
        // reutiliza tal cual. Crearla de nuevo fallaria, y partir de la
        // principal descartaria los commits que ya tuviera.
        run(repo, &["worktree", "add", &path_str, &branch])?;
    }

    Ok(Worktree {
        path,
        branch,
        reused: false,
        branch_created,
    })
}

/// Excluye una ruta del control de versiones para el worktree dado.
///
/// Se escribe en `info/exclude` y NUNCA en el `.gitignore` del usuario: ese
/// fichero esta VERSIONADO, y anadirle una linea seria un cambio que nadie pidio
/// y que acabaria dentro del PR de la story. `info/exclude` no se versiona y
/// hace exactamente el mismo efecto.
///
/// La ruta se pide a git (`rev-parse --git-path info/exclude`) en vez de
/// componer `.git/info/exclude` a mano: en un worktree `.git` NO es un
/// directorio sino un fichero que apunta al `.git/worktrees/<nombre>` del repo
/// principal, asi que la ruta compuesta a mano no existiria.
///
/// MEDIDO, y conviene no llevarse la sorpresa: `--git-path` resuelve
/// `info/exclude` al del repo COMUN, no a uno por worktree — git no tiene un
/// exclude por worktree salvo que se active `extensions.worktreeConfig`. O sea
/// que la linea se escribe UNA vez en el repo principal y vale para todos sus
/// worktrees. Es inofensivo y de hecho es lo que se quiere: el patron es
/// relativo y solo esconde `.ckan/attachments`, un directorio que solo existe
/// donde ckan lo crea, asi que en los demas worktrees no esconde absolutamente
/// nada. La alternativa — un exclude por worktree — exigiria tocar la
/// configuracion del repo del usuario, que es justo lo que se evita.
///
/// Es IDEMPOTENTE: arrancar diez stories del mismo repo no puede dejar la linea
/// repetida diez veces. Y solo anade; no reescribe lo que hubiera, que puede ser
/// del usuario.
pub fn exclude_in_worktree(worktree: &Path, pattern: &str) -> Result<(), WorktreeError> {
    let raw = run(worktree, &["rev-parse", "--git-path", "info/exclude"])?;
    let rel = raw.trim();
    if rel.is_empty() {
        return Err(WorktreeError::Git {
            what: "rev-parse --git-path info/exclude".into(),
            status: None,
            stderr: "git did not report a path for info/exclude".into(),
        });
    }
    // `--git-path` devuelve una ruta relativa AL WORKTREE cuando el .git esta
    // dentro; resolverla contra el worktree deja bien los dos casos.
    let path = worktree.join(rel);

    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == pattern) {
        return Ok(());
    }

    // El directorio `info/` puede no existir en un repo recien creado.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| WorktreeError::Git {
            what: "info/exclude".into(),
            status: None,
            stderr: e.to_string(),
        })?;
    }

    // Se reescribe el fichero entero con lo que ya tenia mas la linea nueva, en
    // vez de abrir en modo append: si lo anterior no terminaba en salto de
    // linea, un append pegaria el patron al final de la linea del usuario y
    // estropearia las dos.
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(pattern);
    out.push('\n');

    // Atomica como el resto de escrituras del proyecto: este fichero puede ser
    // del usuario, y dejarlo a medias le romperia sus propias exclusiones.
    let tmp = path.with_extension("ckan-tmp");
    std::fs::write(&tmp, &out)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            WorktreeError::Git {
                what: "info/exclude".into(),
                status: None,
                stderr: e.to_string(),
            }
        })
}

/// Deshace lo que creo `ensure_for_key`: el worktree y, si la creamos nosotros,
/// tambien la rama.
///
/// La rama se borra aparte porque `git worktree remove` NO la borra, y quedarse
/// solo a medias dejaria un `feat/<slug>` colgado que el usuario no pidio. Se
/// usa `-D` y no `-d` porque la rama recien creada no esta mergeada en ningun
/// sitio y `-d` se negaria; es seguro precisamente porque solo se llega aqui con
/// una rama que acabamos de crear y en la que nadie ha commiteado nada.
///
/// `--force` en el worktree porque el que acabamos de crear esta recien salido
/// de la rama base: no hay nada que perder, y sin el git se niega a borrar si
/// algun proceso ya dejo un fichero dentro.
pub fn remove(repo: &Path, wt: &Worktree) -> Result<(), WorktreeError> {
    let p = wt.path.to_string_lossy().into_owned();
    run(repo, &["worktree", "remove", "--force", &p])?;
    if wt.branch_created {
        run(repo, &["branch", "-D", &wt.branch])?;
    }
    Ok(())
}

/// Raiz del worktree principal del repo.
///
/// Es publica porque la ruta que se ENSENA al confirmar tiene que salir de aqui
/// tambien: si la vista previa partiera del repo del `[[mapping]]` tal cual y ese
/// repo fuera un worktree, ensenaria `<repo>-<slug>` anidado y se crearia
/// `<principal>-<slug>` al lado. MEDIDO sobre un repo desechable apuntado a un
/// worktree: preview `wtrepo-rm-9-rm-55` contra creacion `wtrepo-rm-55`. Lo que
/// se acepta tiene que ser lo que ocurre, que es justo para lo que existe la
/// confirmacion.
///
/// Se comprueba PRIMERO que la ruta sea un repo, y no se deduce del fallo de
/// `worktree list`. MEDIDO: sobre una ruta que no es repo, `worktree list` sale
/// con 128 y `run` devuelve `Git`, asi que el `NotARepo` del final quedaba
/// inalcanzable y el usuario leia "git worktree list --porcelain failed (exit
/// 128): fatal: not a git repository..." en vez del mensaje que le dice DONDE
/// arreglarlo (el bloque `[[mapping]]` de su config). Una ruta mal mapeada es el
/// error mas probable de todo el arranque: merece el mensaje accionable.
pub fn main_worktree(repo: &Path) -> Result<PathBuf, WorktreeError> {
    if !is_repo(repo)? {
        return Err(WorktreeError::NotARepo {
            repo: repo.to_path_buf(),
        });
    }
    let out = run(repo, &["worktree", "list", "--porcelain"])?;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            // El primero que lista git es siempre el principal.
            return Ok(PathBuf::from(p));
        }
    }
    // Es un repo pero no ha listado ningun worktree. No deberia ocurrir, y
    // seguir adelante construiria rutas a partir de nada.
    Err(WorktreeError::NotARepo {
        repo: repo.to_path_buf(),
    })
}

/// Si la ruta esta dentro de un repo de git. `rev-parse --git-dir` es la
/// pregunta barata y estable para esto: sale con codigo != 0 cuando no lo esta,
/// que aqui es una RESPUESTA y no un fallo.
fn is_repo(repo: &Path) -> Result<bool, WorktreeError> {
    status_ok(repo, &["rev-parse", "--git-dir"])
}

/// Como se nombra la rama de un worktree que git no tiene en ninguna.
///
/// `HEAD` desatachado es un estado real (`git worktree add --detach`, o un
/// checkout de un commit suelto) y no se puede callar: el registro que guarda la
/// asignacion tiene que decir en que esta el worktree, y dejarlo con el nombre
/// nominal seria la misma mentira que el hallazgo A1 venia a quitar.
const DETACHED_BRANCH: &str = "(detached HEAD)";

/// La rama en la que git dice que esta el worktree de esa ruta, o `None` si git
/// no conoce ninguno ahi.
///
/// Devuelve la rama REAL y no la nominal a proposito: un worktree que el usuario
/// dejo en otra rama (retomar trabajo y cambiar de rama es rutina, y el alias
/// `wt` crea worktrees con este mismo patron de nombre) se reutiliza igual, pero
/// anunciarlo como `feat/<slug>` mentiria en la confirmacion y meteria una rama
/// equivocada en el registro, que es justo el dato con el que T17 limpiara.
///
/// Se lee del `worktree list --porcelain` que ya se estaba pidiendo, en vez de
/// gastar otra invocacion de git en `branch --show-current`.
fn worktree_branch(repo: &Path, path: &Path) -> Result<Option<String>, WorktreeError> {
    let out = run(repo, &["worktree", "list", "--porcelain"])?;
    let want = path.to_string_lossy();
    // Los registros van separados por una linea en blanco, y la rama viene
    // DESPUES de su `worktree`: hay que quedarse dentro del bloque que interesa.
    let mut inside = false;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            inside = p == want;
            continue;
        }
        if !inside {
            continue;
        }
        if let Some(r) = line.strip_prefix("branch ") {
            // `refs/heads/feat/rm-9` -> `feat/rm-9`. Si algun dia no viniera con
            // ese prefijo, se devuelve tal cual antes que un nombre recortado.
            return Ok(Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string()));
        }
        if line.trim().is_empty() {
            // Fin del bloque sin linea `branch`: es un HEAD desatachado.
            return Ok(Some(DETACHED_BRANCH.to_string()));
        }
    }
    // El ultimo bloque del listado puede no terminar en linea en blanco.
    Ok(if inside {
        Some(DETACHED_BRANCH.to_string())
    } else {
        None
    })
}

/// Si existe una rama local con ese nombre.
fn branch_exists(repo: &Path, branch: &str) -> Result<bool, WorktreeError> {
    let refname = format!("refs/heads/{}", branch);
    // `show-ref --verify` devuelve codigo != 0 cuando no existe, que aqui es una
    // RESPUESTA y no un fallo: por eso se mira el estado a mano en vez de usar
    // `run`, que lo trataria como error.
    Ok(status_ok(
        repo,
        &["show-ref", "--verify", "--quiet", &refname],
    )?)
}

/// Desde donde se parte al crear la rama.
///
/// Se prefiere `origin/<principal>` a la local: una rama local desactualizada
/// arrastraria trabajo viejo al worktree nuevo. Si no hay remota, la local.
fn start_point(repo: &Path) -> String {
    let base = main_branch(repo);
    let remote = format!("refs/remotes/origin/{}", base);
    if status_ok(repo, &["show-ref", "--verify", "--quiet", &remote]).unwrap_or(false) {
        // El fetch es de mejor esfuerzo: sin red seguimos partiendo de la copia
        // local de la remota, que es mejor que no arrancar la tarea.
        let _ = status_ok(repo, &["fetch", "origin", &base]);
        return format!("origin/{}", base);
    }
    base
}

/// Nombre de la rama principal del repo.
///
/// La fuente buena es `origin/HEAD`, que dice cual es la principal SEGUN EL
/// REMOTO. Cuando no esta configurada (MEDIDO: vortextual.com no la tiene) se
/// cae a los nombres habituales.
fn main_branch(repo: &Path) -> String {
    if let Ok(out) = run(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"]) {
        if let Some(name) = out.trim().strip_prefix("refs/remotes/origin/") {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    for candidate in MAIN_BRANCH_FALLBACKS {
        let refname = format!("refs/heads/{}", candidate);
        if status_ok(repo, &["show-ref", "--verify", "--quiet", &refname]).unwrap_or(false) {
            return (*candidate).to_string();
        }
    }
    // Ninguna de las dos existe: devolvemos la primera para que el error de git
    // nombre la rama que se buscaba, en vez de fallar aqui con menos contexto.
    MAIN_BRANCH_FALLBACKS
        .first()
        .copied()
        .unwrap_or("main")
        .to_string()
}

/// Ejecuta git dentro del repo y devuelve su stdout.
fn run(repo: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| WorktreeError::GitMissing {
            source: e.to_string(),
        })?;
    if !out.status.success() {
        return Err(WorktreeError::Git {
            what: args.join(" "),
            status: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Ejecuta git y devuelve solo si termino bien. Para los comandos donde un
/// codigo distinto de cero es una respuesta ("esa rama no existe") y no un
/// fallo.
fn status_ok(repo: &Path, args: &[&str]) -> Result<bool, WorktreeError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| WorktreeError::GitMissing {
            source: e.to_string(),
        })?;
    Ok(out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_becomes_a_lowercase_slug() {
        assert_eq!(slug_for_key("RM-9"), "rm-9");
        assert_eq!(slug_for_key("VT-123"), "vt-123");
    }

    #[test]
    fn the_slug_comes_from_the_key_and_never_from_the_summary() {
        // Lo que justifica la decision: un summary real no produce un nombre de
        // rama utilizable, y la key si.
        assert_eq!(slug_for_key("RM-9"), "rm-9");
        assert_eq!(branch_for_slug(&slug_for_key("RM-9")), "feat/rm-9");
    }

    #[test]
    fn anything_that_is_not_a_safe_character_becomes_one_dash() {
        assert_eq!(slug_for_key("RM 9"), "rm-9");
        assert_eq!(slug_for_key("RM/9"), "rm-9");
        assert_eq!(slug_for_key("RM   9"), "rm-9");
        // Un multibyte tiene que dar UN guion, no uno por byte.
        assert_eq!(slug_for_key("RMñ9"), "rm-9");
        assert_eq!(slug_for_key("RM😀9"), "rm-9");
    }

    #[test]
    fn a_slug_never_starts_or_ends_with_a_dash() {
        // `feat/-rm-9-` seria un nombre de rama feo y, con segun que caracteres,
        // ni siquiera valido.
        assert_eq!(slug_for_key("-RM-9-"), "rm-9");
        assert_eq!(slug_for_key("  RM-9  "), "rm-9");
        assert_eq!(slug_for_key("/RM-9/"), "rm-9");
    }

    #[test]
    fn dots_and_underscores_survive_because_git_accepts_them() {
        assert_eq!(slug_for_key("RM_9.1"), "rm_9.1");
    }

    #[test]
    fn a_key_with_nothing_usable_produces_an_empty_slug() {
        // Se detecta arriba y da `EmptySlug`, en vez de intentar crear una rama
        // llamada `feat/`.
        assert_eq!(slug_for_key(""), "");
        assert_eq!(slug_for_key("///"), "");
        assert_eq!(slug_for_key("😀"), "");
    }

    #[test]
    fn the_worktree_is_a_sibling_of_the_repo() {
        let p = path_for_slug(Path::new("/home/me/revolucionmusic.com"), "rm-9");
        assert_eq!(p, PathBuf::from("/home/me/revolucionmusic.com-rm-9"));
    }

    #[test]
    fn the_path_is_a_sibling_of_the_main_worktree_and_not_of_a_worktree() {
        // Lo que la confirmacion promete tiene que ser lo que se crea. Partir del
        // repo del `[[mapping]]` cuando ese repo es un worktree daba una ruta
        // anidada (`...-rm-9-rm-55`) distinta de la que se creaba de verdad
        // (`...-rm-55`), asi que preview y creacion parten los dos del principal.
        let main = Path::new("/home/me/repo");
        let a_worktree = Path::new("/home/me/repo-rm-9");
        assert_eq!(
            path_for_slug(main, "rm-55"),
            PathBuf::from("/home/me/repo-rm-55")
        );
        assert_ne!(
            path_for_slug(a_worktree, "rm-55"),
            path_for_slug(main, "rm-55")
        );
    }

    #[test]
    fn a_trailing_slash_in_the_repo_path_does_not_nest_the_worktree() {
        // `Path` ignora la barra final, asi que el hermano sigue siendo hermano.
        let p = path_for_slug(Path::new("/home/me/vortextual.com/"), "vt-3");
        assert_eq!(p, PathBuf::from("/home/me/vortextual.com-vt-3"));
    }

    #[test]
    fn the_branch_carries_the_same_prefix_as_the_wt_script() {
        assert_eq!(branch_for_slug("rm-9"), "feat/rm-9");
    }

    /// Repo desechable con un commit, en un temporal y NUNCA en un repo del
    /// usuario. El nombre lo da el llamante, y va bajo un directorio propio del
    /// proceso para que dos ejecuciones simultaneas no se pisen.
    fn scratch_repo(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("ckan-wt-tests-{}", std::process::id()));
        let root = base.join(name);
        let _ = std::fs::remove_dir_all(&root);
        // Los worktrees son hermanos del repo, asi que tambien hay que barrer lo
        // que quedara al lado de una ejecucion anterior.
        if let Some(parent) = root.parent() {
            if let Ok(entries) = std::fs::read_dir(parent) {
                let prefix = format!("{}-", name);
                for e in entries.flatten() {
                    if e.file_name().to_string_lossy().starts_with(&prefix) {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
        }
        let _ = std::fs::create_dir_all(&root);
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            let _ = Command::new("git").arg("-C").arg(&root).args(&args).output();
        }
        root
    }

    #[test]
    fn a_new_worktree_gets_the_branch_of_its_slug() {
        let repo = scratch_repo("wt-new");
        let Ok(wt) = ensure_for_key(&repo, "RM-9") else {
            // Sin git utilizable no hay nada que comprobar; el resto de la suite
            // ya cubre la parte pura.
            return;
        };
        assert_eq!(wt.branch, "feat/rm-9");
        assert!(!wt.reused);
        assert!(wt.branch_created);
        let _ = remove(&repo, &wt);
    }

    #[test]
    fn a_reused_worktree_reports_the_branch_it_is_really_on() {
        // El hallazgo A1: `worktree_exists` solo comparaba la RUTA, asi que un
        // worktree al que el usuario le cambio la rama seguia anunciandose como
        // `feat/<slug>`. Eso mentia en la confirmacion y, peor, guardaba en el
        // registro una rama que T17 borraria por equivocacion.
        let repo = scratch_repo("wt-moved");
        let Ok(first) = ensure_for_key(&repo, "RM-9") else {
            return;
        };
        assert_eq!(first.branch, "feat/rm-9");
        // El usuario cambia de rama dentro del worktree, que es rutina al
        // retomar trabajo.
        let out = Command::new("git")
            .arg("-C")
            .arg(&first.path)
            .args(["checkout", "-q", "-b", "otra-rama"])
            .output();
        assert!(out.map(|o| o.status.success()).unwrap_or(false));

        let Ok(again) = ensure_for_key(&repo, "RM-9") else {
            panic!("el worktree existente tendria que reutilizarse");
        };
        assert!(again.reused);
        assert!(!again.branch_created);
        assert_eq!(again.branch, "otra-rama");
        assert_eq!(again.path, first.path);

        // Y en su rama de siempre sigue diciendo la nominal: el caso normal no
        // puede cambiar de comportamiento.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&again.path)
            .args(["checkout", "-q", "feat/rm-9"])
            .output();
        let Ok(third) = ensure_for_key(&repo, "RM-9") else {
            panic!("el worktree existente tendria que reutilizarse");
        };
        assert!(third.reused);
        assert_eq!(third.branch, "feat/rm-9");

        let _ = remove(&repo, &third);
    }


    #[test]
    fn a_detached_worktree_is_never_announced_as_the_nominal_branch() {
        // Un worktree con HEAD desatachado no esta en ninguna rama. Devolver
        // `feat/<slug>` ahi seria la misma mentira que el hallazgo A1 quitaba,
        // asi que se nombra el estado real.
        let repo = scratch_repo("wt-detached");
        let path = match repo.parent() {
            Some(p) => p.join("wt-detached-x"),
            None => return,
        };
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "--detach",
                &path.to_string_lossy(),
                "HEAD",
            ])
            .output();
        if !out.map(|o| o.status.success()).unwrap_or(false) {
            // Sin git utilizable no hay nada que comprobar aqui.
            return;
        }
        assert_eq!(
            worktree_branch(&repo, &path).ok().flatten().as_deref(),
            Some(DETACHED_BRANCH)
        );
        // Y una ruta donde git no conoce ningun worktree es "no hay", no una
        // rama inventada: es lo que decide si se crea o se reutiliza.
        assert_eq!(worktree_branch(&repo, Path::new("/no/such/wt")).ok().flatten(), None);
    }

    #[test]
    fn an_excluded_directory_never_shows_up_as_untracked() {
        // El criterio que impide que lo que ckan deja en el worktree acabe en el
        // PR de la story. Se comprueba con `git status` DE VERDAD y no leyendo el
        // fichero: lo que importa no es que la linea este escrita, es que git la
        // respete.
        //
        // Se excluye `.ckan` ENTERO y no cada artefacto por separado: dentro caen
        // ya las imagenes (T09d) y la descripcion (T09e), y una exclusion por
        // artefacto obligaria a cada cosa nueva a acordarse de excluirse sola.
        let repo = scratch_repo("wt-exclude");
        let Ok(wt) = ensure_for_key(&repo, "RM-9") else {
            return;
        };

        // SONDA DE CONTROL: sin la exclusion, los dos TIENEN que aparecer. Si
        // `git status --porcelain` no los viera ni siquiera aqui, la medida de
        // abajo no probaria nada.
        let dir = wt.path.join(".ckan/attachments");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("shot.png"), b"\x89PNG");
        let _ = std::fs::write(wt.path.join(".ckan/story.md"), "# Que pasa\n");
        let status = |p: &Path| {
            Command::new("git")
                .arg("-C")
                .arg(p)
                .args(["status", "--porcelain"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        };
        let dirty = status(&wt.path);
        assert!(
            dirty.contains(".ckan"),
            "la sonda no detecta el directorio sin excluir: {:?}",
            dirty
        );

        // Y ahora la medida de verdad: UNA sola exclusion cubre los DOS.
        assert!(exclude_in_worktree(&wt.path, ".ckan").is_ok());
        let clean = status(&wt.path);
        assert!(
            !clean.contains(".ckan"),
            "lo que ckan deja acabaria en el PR: {:?}",
            clean
        );
        // Explicitamente los dos artefactos, para que quitar cualquiera de los
        // dos del alcance de la exclusion rompa este test.
        assert!(!clean.contains("story.md"), "{:?}", clean);
        assert!(!clean.contains("shot.png"), "{:?}", clean);

        // El .gitignore del usuario NO se toca: es un fichero versionado, y
        // anadirle una linea seria un cambio que nadie pidio.
        assert!(!wt.path.join(".gitignore").exists());

        // Idempotente: arrancar la misma story dos veces no repite la linea, y
        // los dos pasos del arranque (imagenes y descripcion) piden lo mismo.
        assert!(exclude_in_worktree(&wt.path, ".ckan").is_ok());
        let excl = std::fs::read_to_string(
            repo.join(".git/worktrees/wt-exclude-rm-9/info/exclude"),
        )
        .or_else(|_| std::fs::read_to_string(repo.join(".git/info/exclude")))
        .unwrap_or_default();
        assert_eq!(
            excl.lines().filter(|l| l.trim() == ".ckan").count(),
            1,
            "{:?}",
            excl
        );

        let _ = remove(&repo, &wt);
    }

    #[test]
    fn excluding_does_not_destroy_what_the_user_already_had() {
        // El fichero puede ser del usuario. Reescribirlo entero le romperia sus
        // propias exclusiones, y un append sin salto de linea previo pegaria el
        // patron al final de la suya, estropeando las dos.
        let repo = scratch_repo("wt-exclude-keep");
        let Ok(wt) = ensure_for_key(&repo, "RM-9") else {
            return;
        };
        let raw = match run(&wt.path, &["rev-parse", "--git-path", "info/exclude"]) {
            Ok(r) => r,
            Err(_) => return,
        };
        let path = wt.path.join(raw.trim());
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        // Sin salto de linea final a proposito: es el caso que rompe el append.
        let _ = std::fs::write(&path, "*.log\nmis-notas.txt");

        assert!(exclude_in_worktree(&wt.path, ".ckan/attachments").is_ok());
        let out = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(out.lines().any(|l| l == "*.log"), "{:?}", out);
        assert!(out.lines().any(|l| l == "mis-notas.txt"), "{:?}", out);
        assert!(out.lines().any(|l| l == ".ckan/attachments"), "{:?}", out);

        let _ = remove(&repo, &wt);
    }

    #[test]
    fn the_error_says_what_broke_and_what_to_do() {
        let e = WorktreeError::NotARepo {
            repo: PathBuf::from("/nope"),
        };
        let s = e.to_string();
        assert!(s.contains("/nope"));
        assert!(s.contains("[[mapping]]"));

        let e = WorktreeError::PathOccupied {
            path: PathBuf::from("/home/me/repo-rm-9"),
        };
        let s = e.to_string();
        assert!(s.contains("/home/me/repo-rm-9"));
        assert!(s.contains("already exists"));

        let e = WorktreeError::Git {
            what: "worktree add".into(),
            status: Some(128),
            stderr: "fatal: boom\n".into(),
        };
        let s = e.to_string();
        assert!(s.contains("worktree add"));
        assert!(s.contains("128"));
        assert!(s.contains("boom"));
    }
}


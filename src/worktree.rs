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
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Prefijo de la rama. Mismo valor por defecto que `wt` (`WT_BRANCH_PREFIX`),
/// para que las ramas que crea ckan sean indistinguibles de las que ya hay.
const BRANCH_PREFIX: &str = "feat";

/// El tope de `is_usable`. Un segundo: la pregunta es LOCAL —git mirando un
/// `.git` en disco— asi que en el caso sano vuelve en milisegundos, y lo que el
/// tope protege es el caso enfermo: un git LENTO o COLGADO de forma CORTABLE.
///
/// # Lo que este tope NO cubre, dicho con la verdad
///
/// Aqui se nombraba "un disco de red colgado" como caso cubierto, y era FALSO. Un
/// proceso parado en una I/O de disco de red queda en estado `D` —*uninterruptible
/// sleep*— y NO SE PUEDE MATAR, ni con `SIGKILL`: es una propiedad del kernel, y
/// tampoco puede el `timeout` de coreutils. Lo que este tope hace en ese caso es
/// dejar de ESPERAR la respuesta y contestar `false`; el proceso sigue ahi hasta
/// que la I/O vuelva. Hay fallos que no son arreglables desde el codigo, y
/// documentarlos con la verdad es el arreglo — prometer que se cubren es el
/// defecto.
///
/// Se multiplica por el numero de stories publicadas, que es la otra razon para
/// que sea corto: `stories_awaiting_review` las recorre en serie. Y esa
/// multiplicacion se suma ademas a la del tope de `gh` contra el periodo del
/// ciclo: ver `app::REVIEW_BUDGET`, que es quien mira el total.
const USABLE_TIMEOUT: Duration = Duration::from_secs(1);

/// El tope de `is_usable`, para que `app.rs` pueda SUMARLO con el de `gh` y medir
/// que el total cabe en el periodo del ciclo. Solo tests: produccion lo usa por la
/// constante. Ver `app::REVIEW_BUDGET`.
#[cfg(test)]
pub fn usable_timeout() -> Duration {
    USABLE_TIMEOUT
}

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

/// Si en esa ruta hay un worktree que git puede USAR de verdad.
///
/// Es la pregunta que ni `is_dir()` ni el registro de git contestan por separado,
/// y por eso existe: decidir la EXISTENCIA por una fuente y la VALIDEZ por otra
/// las hace discrepar. MEDIDO con `rm -rf wt/* wt/.git`, que es lo que deja un
/// borrado del CONTENIDO, un disco desmontado (el mountpoint queda como
/// directorio vacio) o un `rm -rf` interrumpido:
///
///   `is_dir()`                      -> true
///   `wt/.git`                       -> no existe
///   `worktree list --porcelain`     -> SIGUE registrando wt, con `prunable`
///   `git status` dentro             -> fatal: not a git repository
///   `gh` dentro                     -> ARRANCA (rc=0 con `--version`) y falla por stderr
///
/// O sea que el hueco no lo ve nadie: el spawn no falla —el binario existe y el
/// `cwd` es valido— asi que no pasa por `spawn_error`, y `is_dir()` dice que si.
/// Sin esta pregunta, el polling lanzaba un `gh` por ciclo que falla siempre, en
/// silencio y para siempre, con la tarjeta afirmando `⇧ PR open`.
///
/// Se pregunta con `rev-parse --git-dir` DENTRO de la ruta y no leyendo la linea
/// `prunable` del porcelain del repo, y la diferencia es medible: hay un segundo
/// hueco —`.git` presente pero apuntando a un gitdir que ya no esta, lo que deja
/// un `rm -rf .git/worktrees/<n>` en el repo principal— en el que git BORRA la
/// entrada del porcelain entera, asi que no hay `prunable` que leer y el
/// registro simplemente calla. Preguntar desde dentro cubre los dos huecos con
/// una sola pregunta, y ademas no necesita saber cual es el repo principal: el
/// polling solo tiene la ruta del worktree.
///
/// Un fallo de git —no esta instalado— devuelve `false`: sin git no hay worktree
/// utilizable, que es exactamente lo que esta funcion contesta.
///
/// # CON TOPE DE TIEMPO, al reves que el resto del modulo
///
/// Es la UNICA llamada a git que corre dentro del polling, y encima sobre la
/// ruta que MAS probable es que sea lenta: uno de los huecos que esta funcion
/// existe para detectar es un DISCO DE RED DESMONTADO. Con `output()` —lo que
/// hace el resto del modulo, que corre siempre bajo una accion del usuario— un
/// git lento congela la TUI entera, y la guia lo dice: una llamada a un proceso
/// externo sin timeout cuelga la interfaz. Es la misma regla que ya aplica
/// `github.rs` a `gh`.
///
/// Lo que el tope cubre es el git LENTO o COLGADO DE FORMA CORTABLE, y no todo:
/// un proceso atascado en una I/O de disco de red queda en estado `D` y no se
/// puede matar ni con `SIGKILL`. Ver `USABLE_TIMEOUT` para el detalle y para por
/// que documentarlo es el arreglo.
///
/// Que sea deliberadamente distinta de `run`/`status_ok` es el motivo de que
/// tenga runner propio y no se cambien aquellas: las demas llamadas se disparan
/// con una tecla y el usuario sabe que esta esperando algo suyo.
pub fn is_usable(path: &Path) -> bool {
    is_usable_within(path, USABLE_TIMEOUT)
}

/// `is_usable` con el tope suelto, que es la funcion de verdad.
///
/// El tope es un parametro y no una constante leida aqui dentro para que el test
/// pueda medir ESTA MISMA funcion —la que corre en produccion— con un tope corto
/// en vez de tener que esperar el segundo real o, peor, medir el runner por
/// separado y dejar sin cubrir el cable entre los dos: con el tope cableado
/// aqui, quitarselo a `is_usable` no rompia ningun test. MEDIDO como mutacion
/// superviviente antes de partirla en dos.
fn is_usable_within(path: &Path, limit: Duration) -> bool {
    if !path.is_dir() {
        return false;
    }
    // `-C <ruta>` y no `--git-dir`: lo que se pregunta es si git, ENTRANDO ahi,
    // encuentra un repositorio. Un codigo distinto de cero es la RESPUESTA "no",
    // no un fallo, y por eso se mira el estado y no la salida.
    //
    // Agotar el tope tambien es "no usable", y es la respuesta correcta: un
    // worktree del que git no consigue decir nada en un segundo no es un sitio
    // desde el que preguntarle a `gh` por un review.
    status_within(path, &["rev-parse", "--git-dir"], limit).unwrap_or(false)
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
    //
    // La EXISTENCIA se decide por el DIRECTORIO y no solo por el registro de git.
    // Un `rm -rf` deja el worktree REGISTRADO —sigue saliendo en `worktree list
    // --porcelain`, con una linea `prunable`— asi que preguntando solo a git esto
    // devolvia `reused: true` con una ruta que NO EXISTE: la sesion arrancaba con
    // `cd` a un directorio borrado y el polling de reviews no volvia nunca.
    //
    // Y ese borrado es el caso NORMAL, no uno raro: publicar es lo ultimo que hace
    // la sesion, la ayuda sugiere borrar el worktree, y ckan le ofrece al usuario
    // `press s` para rehacerlo justo cuando se lo han borrado. Una instruccion que
    // no funciona es peor que ninguna instruccion.
    //
    // Y la existencia no basta: tiene que ser un worktree USABLE (`is_usable`).
    // Un directorio VACIADO —`rm -rf wt/* wt/.git`, o un disco desmontado— pasa
    // el `is_dir()` y sigue REGISTRADO en git, asi que esto devolvia `reused:
    // true` sobre un hueco desde el que ni git ni `gh` pueden trabajar: la misma
    // avería que el borrado entero, entrando por la otra puerta. Con la
    // comprobacion, `press s` lo rehace igual que rehace el borrado.
    if path.is_dir() && is_usable(&path) {
        if let Some(real) = worktree_branch(repo, &path)? {
            return Ok(Worktree {
                path,
                branch: real,
                reused: true,
                branch_created: false,
            });
        }
        // Existe en disco, git funciona ahi, pero no es un worktree que este
        // registro conozca: no es nuestro y no se toca.
        return Err(WorktreeError::PathOccupied { path });
    }
    // Un directorio que existe pero NO es un worktree usable hay que quitarlo de
    // en medio para poder rehacerlo: `worktree add` se niega si la ruta esta
    // ocupada. Se retira SOLO SI ESTA VACIO, con `remove_dir`, que falla si no lo
    // esta — y esa es toda la salvaguarda: el hueco tipico (un `rm -rf` del
    // contenido, un disco desmontado) es un directorio vacio, mientras que uno
    // con ficheros dentro guarda algo del usuario que ckan no ha creado y que
    // NUNCA borra. Ese caso cae al `PathOccupied` de abajo, que dice que hacer.
    //
    // Su fallo no aborta a proposito: si no se pudo retirar, `worktree add` dira
    // que la ruta sigue ocupada, con el mensaje de git y no con uno inventado.
    if path.is_dir() {
        let _ = std::fs::remove_dir(&path);
        if path.exists() {
            return Err(WorktreeError::PathOccupied { path });
        }
    }
    // Lo que hay en la ruta y NO es un directorio tambien esta ocupandola, y se
    // dice con las MISMAS palabras: `PathOccupied` explica que hacer ("move it
    // out of the way"), y dejarlo caer hasta git cambiaria ese mensaje por un
    // `fatal: '...' already exists` que no dice ninguna de las dos cosas —MEDIDO
    // con un fichero en la ruta—. La condicion de arriba es `is_dir` y no
    // `exists` a proposito, asi que este caso hay que recogerlo aqui.
    if path.exists() {
        return Err(WorktreeError::PathOccupied { path });
    }

    let path_str = path.to_string_lossy().into_owned();
    // El directorio no esta, pero git puede seguir teniendolo registrado. Sin
    // limpiar ese registro, `worktree add` se niega: MEDIDO, `fatal: '...' is a
    // missing but already registered worktree; use 'add -f' to override, or
    // 'prune' or 'remove' to clear`.
    //
    // Se poda con `prune` y NO se fuerza con `add -f`: `prune` retira SOLO los
    // registros cuyo directorio ya no existe —es su definicion— mientras que `-f`
    // le diria a git que pise lo que encuentre, que sobre un worktree vivo seria
    // destruir trabajo del usuario. Aqui ya consta que el directorio no esta, asi
    // que podar no puede llevarse por delante nada de nadie.
    //
    // Su fallo NO aborta: si no habia nada que podar, `worktree add` funciona
    // igual, y si lo habia el propio `add` dira que no pudo.
    let _ = run(repo, &["worktree", "prune"]);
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

/// El remoto contra el que se publica. Aislado aqui por el mismo motivo que
/// `BRANCH_PREFIX`: es la convencion del usuario, no una ley. `start_point` ya
/// asumia este nombre para la rama base, asi que la constante ademas junta en
/// un sitio lo que estaba escrito dos veces.
const REMOTE: &str = "origin";

/// Si el worktree no tiene cambios sin commitear.
///
/// `status --porcelain` vacio es limpio. Incluye los ficheros sin seguir, y eso
/// es lo que se quiere: un fichero nuevo que la sesion escribio y no anadio no
/// entraria en el PR, y decirle al usuario que el PR lleva su trabajo cuando se
/// queda fuera seria un aviso que miente. Lo que ckan deja en el worktree no
/// cuenta: `.ckan/` esta excluido (ver `exclude_in_worktree`), asi que no ensucia
/// esta respuesta.
///
/// Devuelve `Result` y no un `bool` a secas: si git no contesta, no se sabe si
/// hay cambios, y colapsar eso en "esta limpio" publicaria un PR dando por
/// bueno un worktree que nadie ha mirado.
pub fn is_clean(worktree: &Path) -> Result<bool, WorktreeError> {
    let out = run(worktree, &["status", "--porcelain"])?;
    Ok(out.trim().is_empty())
}

/// La rama principal SEGUN EL REMOTO, que es la base del Pull Request.
///
/// Se PREGUNTA y no se cablea `main`: los dos repos medidos la usan, pero
/// convertir un supuesto medido en dos sitios en una ley del codigo es el mismo
/// error que `BLOCKED_STATES` evito al no inventar estados. Un repo con
/// `master`, o con una rama de integracion propia, abriria el PR contra una base
/// que no es la suya.
///
/// Es `main_branch` con otro nombre publico a proposito: aquella es privada y
/// habla de "de donde parto al crear la rama", esta habla de "contra que se
/// mergea". Hoy son el mismo dato y por eso comparten implementacion; separarlas
/// en dos copias las haria divergir.
pub fn base_branch(repo: &Path) -> String {
    main_branch(repo)
}

/// Que paso al intentar poner el repo al dia tras un merge.
///
/// Los tres desenlaces se distinguen porque SE CUENTAN distinto: uno es trabajo
/// hecho, otro es una decision de no tocar nada, y el tercero es un fallo. Un
/// booleano juntaria los dos ultimos y el usuario no sabria si su repo esta al
/// dia o no.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pulled {
    /// El repo esta al dia.
    Ok,
    /// NO se hizo, y por que. El repo se queda EXACTAMENTE como estaba.
    Skipped(String),
    /// Se intento y git dijo que no. El motivo, en una linea.
    Failed(String),
}

/// Pone la rama base del repo al dia despues de un merge, SI ES SEGURO.
///
/// # Por que hace falta
///
/// El merge ocurre EN GITHUB, asi que el repo local se queda sin el commit que
/// acaba de aterrizar en la base. Lo noto el usuario en el sitio donde importa:
/// `p` abre la sesion de despliegue sobre ese repo, y esa sesion miraria una
/// copia que NO incluye el trabajo que va a desplegar.
///
/// # Las dos guardas, y por que no se levantan
///
/// **Solo si estas EN la rama base y el arbol esta LIMPIO.** Fuera de eso no se
/// hace nada y se dice. Es el mismo criterio que `w`, que se niega a borrar un
/// worktree con trabajo sin commitear: *ckan no mueve ficheros del usuario bajo
/// sus pies*. Un `pull` sobre otra rama la mezclaria con la base, y sobre un
/// arbol sucio puede abortar a medias o dejar conflictos que el usuario no pidio
/// y que tiene que resolver el.
///
/// **NUNCA aborta lo que venia antes.** Quien llama ya mergeo: el merge no se
/// deshace, asi que esto es lo ultimo y lo mas suave del camino. Un fallo aqui se
/// CUENTA, no se propaga como si el merge hubiera ido mal.
pub fn pull_base(repo: &Path) -> Pulled {
    let base = base_branch(repo);

    // 1. ¿En que rama esta? Una respuesta que no se puede leer se trata como "no
    // lo se", y ahi no se toca nada: es el caso recuperable.
    let actual = match run(repo, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(s) => s.trim().to_string(),
        Err(e) => return Pulled::Skipped(format!("cannot tell the branch: {}", short(&e))),
    };
    if actual != base {
        return Pulled::Skipped(format!("you are on {}", actual));
    }

    // 2. ¿Arbol limpio? Mismo criterio con el error: sin saberlo, no se toca.
    match is_clean(repo) {
        Ok(true) => {}
        Ok(false) => return Pulled::Skipped("you have uncommitted changes".to_string()),
        Err(e) => return Pulled::Skipped(format!("cannot tell if it is clean: {}", short(&e))),
    }

    // 3. Y ahora si. `--ff-only` no es un adorno: sin el, un `pull` con divergencia
    // crearia un commit de merge en la rama del usuario —o abriria un editor— que
    // es justo lo que estas guardas existen para no hacer. Si no avanza en linea
    // recta, se cuenta y se deja como estaba.
    match run(repo, &["pull", "--ff-only", REMOTE, &base]) {
        Ok(_) => Pulled::Ok,
        Err(e) => Pulled::Failed(short(&e)),
    }
}

/// La primera linea de un error de git, para que quepa en la barra de estado.
fn short(e: &WorktreeError) -> String {
    e.to_string()
        .lines()
        .next()
        .unwrap_or("git failed")
        .to_string()
}

/// Si la rama tiene commits que el remoto todavia no conoce.
///
/// Sirve para CONTAR lo que paso, no para decidir si se empuja: se empuja igual,
/// y esta pregunta solo distingue "se subio trabajo nuevo" de "ya estaba todo
/// alla". Decir "pushed" de un push que no movio ni un commit seria un aviso que
/// miente, aunque de los inofensivos.
///
/// Hay que preguntarlo ANTES de empujar: despues la respuesta es siempre "nada".
///
/// `None` es "no se pudo saber", y no se colapsa en un booleano aqui: quien
/// llama decide, y lo que decide es solo el verbo de un mensaje.
pub fn has_unpushed(worktree: &Path, branch: &str) -> Option<bool> {
    // Contra la copia local de la rama remota. Si no existe (la rama es nueva en
    // el remoto), TODO esta sin empujar, que es la respuesta correcta.
    let remote_ref = format!("refs/remotes/{}/{}", REMOTE, branch);
    if !status_ok(worktree, &["show-ref", "--verify", "--quiet", &remote_ref]).unwrap_or(false) {
        return Some(true);
    }
    let range = format!("{}/{}..{}", REMOTE, branch, branch);
    let out = run(worktree, &["rev-list", "--count", &range]).ok()?;
    let n: u64 = out.trim().parse().ok()?;
    Some(n > 0)
}

/// Empuja la rama del worktree al remoto y la deja siguiendo a la de alla.
///
/// # El refspec es EXPLICITO, y esto es un arreglo de seguridad
///
/// Se manda `feat/x:refs/heads/feat/x` y NO `feat/x` a secas. MEDIDO en la sonda
/// de T12, y es el fallo mas grave que ha aparecido en esta tarea: con
/// `push.default = upstream` en la configuracion GLOBAL del usuario —que es la
/// que tiene—, `git push -u origin feat/vt-70` NO crea `feat/vt-70` en el
/// remoto: empuja esos commits AL UPSTREAM de la rama, que es `origin/main`
/// porque la rama se creo desde ahi. Reproducido sobre un bare desechable: el
/// commit de la story acabo en `refs/heads/main` del remoto y `feat/vt-70` no
/// existia. En un repo de verdad eso es escribir en la rama principal del
/// equipo, y ckan ademas anunciaba "PR opened" tan tranquilo.
///
/// La configuracion del usuario no es negociable ni se le toca: lo que se
/// arregla es la orden. Un refspec con destino escrito entero no depende de
/// `push.default`, ni de `remote.<name>.push`, ni del upstream que tenga la
/// rama. Dice a que ref del remoto va, y va ahi.
///
/// `-u` deja la rama siguiendo a la SUYA de alla —ya con el refspec bueno— y no
/// es cosmetico: `gh pr create --head` resuelve mejor con upstream puesto. La
/// segunda vez es inofensivo: reescribe el upstream con el mismo valor.
///
/// NADA de `--force`: la rama puede tener commits que no son de esta sesion, y
/// un push forzado los borraria del remoto sin preguntar. Si el push se rechaza
/// por historia divergente, se dice y no se insiste — eso lo arregla el usuario,
/// que es el unico que sabe cual de las dos historias vale.
///
/// El COMMIT no es cosa de esta funcion ni de este programa: lo hace la sesion.
/// Adivinar que entra en un commit ajeno es la peor clase de automatizacion.
///
/// # Se COMPRUEBA que la rama llego, no basta con que git saliera con 0
///
/// Un codigo de salida NO prueba un efecto, y aqui esta MEDIDO: el push del
/// caso de arriba salia con 0 y decia "Everything up-to-date" mientras la rama
/// NO EXISTIA en el remoto. El refspec explicito cierra esa raiz, pero la
/// pregunta cuesta una invocacion de git y lo que evita es abrir un Pull Request
/// sobre una rama que no esta: `gh` fallaria despues con un mensaje sobre
/// GitHub, mandando a mirar donde no es.
pub fn push_branch(worktree: &Path, branch: &str) -> Result<(), WorktreeError> {
    let refspec = format!("{}:refs/heads/{}", branch, branch);
    run(worktree, &["push", "-u", REMOTE, &refspec])?;
    let remote_ref = format!("refs/remotes/{}/{}", REMOTE, branch);
    if status_ok(worktree, &["show-ref", "--verify", "--quiet", &remote_ref])? {
        return Ok(());
    }
    Err(WorktreeError::Git {
        what: format!("push {}", refspec),
        status: None,
        stderr: format!(
            "git exited fine but {}/{} is still not there, so nothing proves the branch reached the remote",
            REMOTE, branch
        ),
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

/// Cuantos cambios sin commitear hay en el worktree, con TOPE DE TIEMPO.
///
/// Es un NUMERO y no un booleano porque es lo que la confirmacion ensena: el
/// usuario pidio leer "3", no "hay cambios". Un generico no le deja decidir —tres
/// ficheros tocados es un descuido, treinta es una tarde de trabajo— y ademas no
/// distingue "no hay nada" de "no lo se", que es justo lo que hay que distinguir
/// antes de DESTRUIR un directorio.
///
/// `None` es "no se pudo saber", y NO se colapsa en cero: un fallo de un comando
/// externo no es un valor de negocio. Que git no conteste no significa "esta
/// limpio", y quien decide sobre un borrado irreversible con esa respuesta estaria
/// borrando trabajo por un timeout. Ver `remove_for_key`, que lo trata como
/// negativa.
///
/// Cuenta LINEAS de `status --porcelain`, que es una por ruta afectada e incluye
/// los ficheros sin seguir — por lo mismo que en `is_clean`: un fichero nuevo que
/// la sesion escribio y no anadio es trabajo del usuario que un borrado destruye
/// igual.
///
/// # El tope, y por que es EL MISMO que el de `is_usable`
///
/// Se pregunta por la MISMA ruta que `is_usable` —el worktree, que es lo que
/// puede estar en un disco de red— y con la misma urgencia: esto corre bajo una
/// tecla, y la respuesta decide un borrado. Un git colgado no puede dejar la TUI
/// muda; agotar el tope es `None`, o sea "no lo se", que aqui BLOQUEA el borrado
/// en vez de permitirlo.
pub fn uncommitted_changes(worktree: &Path) -> Option<usize> {
    let out = output_within(worktree, &["status", "--porcelain"], USABLE_TIMEOUT).ok()?;
    if !out.ok {
        return None;
    }
    Some(out.stdout.lines().filter(|l| !l.trim().is_empty()).count())
}

/// Como quedo la limpieza de una story.
///
/// Lleva `branch_deleted` aparte de la ruta porque son dos efectos distintos y el
/// usuario tiene que poder leer cual ocurrio: el worktree se borra siempre que se
/// llegue aqui, y la rama solo si git acepta borrarla (ver `remove_for_key`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleaned {
    pub path: PathBuf,
    pub branch: String,
    /// Si la rama LOCAL se borro. `false` no es un fallo: `branch -d` se niega
    /// cuando la rama no esta mergeada, y esa negativa es la red que se quiere.
    pub branch_deleted: bool,
    /// Por que NO se borro la rama, cuando no se borro. Es el dato que distingue
    /// "no hacia falta" de "git dijo que no", y sin el el usuario no sabe que le
    /// queda una rama viva en su repo.
    pub branch_kept: Option<String>,
}

/// Por que NO se limpio.
///
/// Son variantes TIPADAS y no un `String` porque quien llama decide cosas
/// distintas con cada una —y sobre todo porque el rojo tiene que decir LA CAUSA:
/// sucio, ruta inexistente y fallo de git no son el mismo problema ni se arreglan
/// igual.
#[derive(Debug)]
pub enum CleanupError {
    /// Hay cambios sin commitear DENTRO. NO SE BORRA, ni aunque el usuario haya
    /// confirmado: la confirmacion protege de un descuido, no de que el usuario no
    /// sepa lo que hay dentro.
    Dirty { path: PathBuf, changes: usize },
    /// No se pudo saber si estaba limpio (git colgado, mudo, o el worktree ya no
    /// es utilizable). Tampoco se borra: "no lo se" no es "no hay nada".
    Unknown { path: PathBuf },
    /// La ruta registrada ya no existe. No es un fallo del usuario ni hay nada que
    /// borrar; se dice y se limpia el registro.
    Missing { path: PathBuf },
    /// Git se nego a borrar el worktree. Su `stderr` viaja entero: es git quien
    /// sabe por que.
    Git(WorktreeError),
}

impl fmt::Display for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Dice EL NUMERO y LA RUTA, que son los dos datos que el usuario pidio:
            // el numero para calibrar que se juega, y la ruta para detectar que
            // ckan apunta al sitio equivocado.
            CleanupError::Dirty { path, changes } => write!(
                f,
                "{} uncommitted {} in {} · nothing removed. Commit them, or remove it by hand if you really want it gone.",
                changes,
                plural_changes(*changes),
                path.display()
            ),
            CleanupError::Unknown { path } => write!(
                f,
                "cannot tell whether {} has uncommitted work · nothing removed. Check it by hand.",
                path.display()
            ),
            CleanupError::Missing { path } => {
                write!(f, "{} is already gone · nothing to remove", path.display())
            }
            CleanupError::Git(e) => write!(f, "{}", e),
        }
    }
}

/// "1 change" / "2 changes". Por lo mismo que `ui::plural_rows`: una `s` de mas
/// en el singular queda descuidada justo en el mensaje que mas se lee.
pub(crate) fn plural_changes(n: usize) -> &'static str {
    if n == 1 {
        "change"
    } else {
        "changes"
    }
}

/// Borra el worktree de una story y su rama LOCAL. Simetrica de `ensure_for_key`.
///
/// # POR LA RUTA EXACTA, NUNCA POR PATRON
///
/// La ruta la da el llamante desde el REGISTRO (`store::Assignments`), que es
/// donde se guardo al crearla, y se pasa a git tal cual. Aqui no se compone una
/// ruta con el slug ni se expande ningun comodin: un barrido con comodin sobre un
/// directorio del usuario no es limpieza, es una apuesta, y este proyecto ya pago
/// un aviso de seguridad por un `rm -rf` con patron.
///
/// # LAS DOS NEGATIVAS DE GIT SON LA RED, Y SON GRATIS
///
/// - `worktree remove` **SIN `--force`**: sin la bandera git se niega solo si hay
///   cambios sin commitear. `--force` es EXACTAMENTE lo que anula esa red, asi que
///   no se pasa nunca. Es deliberadamente distinto de `remove`, que si la pasa
///   porque alli el worktree acaba de crearse y no tiene nada dentro.
/// - `branch -d` **en minuscula**: `-d` se niega si la rama no esta mergeada.
///   `-D` no se niega a nada, y aqui lo que hay dentro son commits del usuario.
///
/// La comprobacion propia (`uncommitted_changes`) NO sustituye a la de git: existe
/// para poder DECIR EL NUMERO antes de aceptar y para negarse sin gastar un
/// proceso. Si las dos fallaran, la de git sigue puesta.
///
/// # LA RAMA REMOTA NO SE TOCA
///
/// La local es recreable desde el remoto en un comando; la remota la comparte el
/// usuario con su equipo y GitHub ya ofrece borrarla al mergear. Aqui no se
/// invoca `push --delete` en ningun brazo, y hay un test que lo mide contra el
/// remoto.
///
/// # IDEMPOTENTE
///
/// Sobre una ruta que ya no existe devuelve `Missing`, que el llamante trata como
/// "ya estaba hecho" y no como un error feo: pulsar la tecla dos veces es lo que
/// cualquiera hace cuando no esta seguro de si la primera funciono.
pub fn remove_for_key(repo: &Path, path: &Path, branch: &str) -> Result<Cleaned, CleanupError> {
    // SE VUELVE A MIRAR EL DISCO, aqui y no en una bandera que alguien puso antes:
    // entre la confirmacion y esta llamada el usuario puede haber borrado el
    // directorio a mano, o haber escrito dentro. Un flag que sustituye a una
    // comprobacion se queda pegado.
    if !path.exists() {
        return Err(CleanupError::Missing {
            path: path.to_path_buf(),
        });
    }
    // Y LO SUCIO SE MIDE OTRA VEZ, por lo mismo. El numero que se ensena en la
    // confirmacion es el de aquel momento; el que decide es este.
    match uncommitted_changes(path) {
        Some(0) => {}
        Some(n) => {
            return Err(CleanupError::Dirty {
                path: path.to_path_buf(),
                changes: n,
            })
        }
        // "No lo se" NO es "no hay nada": sin saberlo no se destruye.
        None => {
            return Err(CleanupError::Unknown {
                path: path.to_path_buf(),
            })
        }
    }

    let p = path.to_string_lossy().into_owned();
    // SIN `--force`. Ver arriba: es la red de git, y pasarla es anularla.
    run(repo, &["worktree", "remove", &p]).map_err(CleanupError::Git)?;

    // La rama va DESPUES y su fallo NO deshace el borrado del worktree: no se
    // puede deshacer, y ademas quedarse con la rama viva es el resultado seguro.
    // Se cuenta como `branch_kept` para que el usuario se entere.
    let mut branch_deleted = false;
    let mut branch_kept = None;
    // `-d` en minuscula, que es la segunda negativa de git.
    match run(repo, &["branch", "-d", branch]) {
        Ok(_) => branch_deleted = true,
        Err(e) => {
            // El texto de git dice si fue "not fully merged" u otra cosa; se
            // traslada tal cual en vez de traducirlo a un generico, porque es
            // justo la causa que el usuario necesita para decidir.
            branch_kept = Some(git_reason(&e));
        }
    }

    Ok(Cleaned {
        path: path.to_path_buf(),
        branch: branch.to_string(),
        branch_deleted,
        branch_kept,
    })
}

/// La razon que git dio, en una linea y sin el ruido del comando.
///
/// Se queda con la PRIMERA linea del stderr: git escribe ahi la causa ("error:
/// the branch 'feat/x' is not fully merged") y despues una sugerencia de dos
/// lineas que no cabe en la barra de estado.
fn git_reason(e: &WorktreeError) -> String {
    if let WorktreeError::Git { stderr, .. } = e {
        let first = stderr
            .lines()
            .map(|l| l.trim())
            .find(|l| !l.is_empty())
            .unwrap_or("");
        if !first.is_empty() {
            // El prefijo `error: ` de git no aporta nada dentro de un mensaje que
            // ya se lee como un aviso.
            return first.trim_start_matches("error: ").to_string();
        }
    }
    e.to_string()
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
    let remote = format!("refs/remotes/{}/{}", REMOTE, base);
    if status_ok(repo, &["show-ref", "--verify", "--quiet", &remote]).unwrap_or(false) {
        // El fetch es de mejor esfuerzo: sin red seguimos partiendo de la copia
        // local de la remota, que es mejor que no arrancar la tarea.
        let _ = status_ok(repo, &["fetch", REMOTE, &base]);
        return format!("{}/{}", REMOTE, base);
    }
    base
}

/// Nombre de la rama principal del repo.
///
/// La fuente buena es `origin/HEAD`, que dice cual es la principal SEGUN EL
/// REMOTO. Cuando no esta configurada (MEDIDO: vortextual.com no la tiene) se
/// cae a los nombres habituales.
fn main_branch(repo: &Path) -> String {
    let head_ref = format!("refs/remotes/{}/HEAD", REMOTE);
    let prefix = format!("refs/remotes/{}/", REMOTE);
    if let Ok(out) = run(repo, &["symbolic-ref", &head_ref]) {
        if let Some(name) = out.trim().strip_prefix(&prefix) {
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

/// Como `status_ok` pero con TOPE DE TIEMPO: agotarlo es un fallo, no un
/// bloqueo. Ver `is_usable`, que es quien lo necesita y por que.
///
/// Es una capa fina sobre `output_within` y no una copia suya: son LA MISMA ruta
/// acotada a git, y tener dos habria dejado expresable que una llevara el tope y
/// la otra no. Aqui la salida no se usa, asi que se pide sin capturarla — que es
/// ademas el caso barato.
fn status_within(repo: &Path, args: &[&str], limit: Duration) -> Result<bool, WorktreeError> {
    output_within_inner(repo, args, limit, false).map(|o| o.ok)
}

/// Lo que un git acotado devolvio.
struct Bounded {
    ok: bool,
    stdout: String,
}

/// `status_within` CON la salida, para los sitios que necesitan leerla —hoy
/// `uncommitted_changes`, que tiene que CONTAR lineas y no solo saber si hubo
/// alguna.
///
/// Misma ruta y mismo tope: lo que cambia es si la tuberia se captura.
fn output_within(repo: &Path, args: &[&str], limit: Duration) -> Result<Bounded, WorktreeError> {
    output_within_inner(repo, args, limit, true)
}

/// La ruta acotada a git, con la captura como parametro.
///
/// # Sin capturar, las tuberias SE ANULAN
///
/// `Stdio::null()` es lo que hace seguro sondear sin drenar: `github.rs` necesita
/// un hilo por tuberia porque LEE la salida —y midio que a 64 KB el hijo se
/// bloquea escribiendo y el tope no protege—, pero cuando la salida no se usa,
/// sin tuberia no hay nada que se pueda llenar.
///
/// # Capturando, HAY QUE DRENAR
///
/// Y ese es justo el caso de 64 KB, que aqui NO es teorico: `status --porcelain`
/// escribe una linea por ruta afectada, y MEDIDO son ~12,6 bytes por fichero, o
/// sea que un worktree con ~5.200 ficheros sin seguir —una carpeta de `node_modules`
/// sin ignorar— llena la tuberia. Sin drenar, el hijo se bloquearia escribiendo,
/// nunca terminaria, y el tope solo lo mataria al final: la TUI congelada un
/// segundo entero en el camino que decide un borrado. Se drena con un hilo, igual
/// que `github.rs`.
///
/// Al agotarse el tope se MATA y se recoge con `wait` —eso evita el zombi— y los
/// hilos de drenaje SE SUELTAN sin unirlos, por lo mismo que `github.rs` midio:
/// un nieto vivo mantiene abierto el extremo de escritura, y esperarlo seria
/// exactamente lo que el tope existe para no hacer.
///
/// El sondeo es a mano porque la stdlib no trae `wait_timeout` y no se anaden
/// dependencias, igual que en `github.rs`.
fn output_within_inner(
    repo: &Path,
    args: &[&str],
    limit: Duration,
    capture: bool,
) -> Result<Bounded, WorktreeError> {
    let pipe = || if capture { Stdio::piped() } else { Stdio::null() };
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(pipe())
        .stderr(pipe())
        .spawn()
        .map_err(|e| WorktreeError::GitMissing {
            source: e.to_string(),
        })?;
    // Los hilos arrancan ANTES del bucle: si esperaran a que el proceso terminase
    // no habria nadie vaciando la tuberia y el hijo no terminaria.
    let mut drain_out = child.stdout.take().map(drain);
    let drain_err = child.stderr.take().map(drain);
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Aqui SI se espera al hilo: el proceso ya termino, asi que lo que
                // queda en la tuberia son los bytes que ya escribio.
                let stdout = drain_out
                    .take()
                    .map(|h| h.join().unwrap_or_default())
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                drop(drain_err);
                return Ok(Bounded {
                    ok: status.success(),
                    stdout,
                });
            }
            // Sigue vivo: o queda tiempo y se sondea otra vez, o se acabo.
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Los hilos SE SUELTAN, no se unen: ver el doc de arriba.
                    drop(drain_out);
                    drop(drain_err);
                    return Err(WorktreeError::GitMissing {
                        source: format!("git {} timed out", args.join(" ")),
                    });
                }
                // 20 ms: no se nota —el polling corre cada 60 s— y no gasta el
                // procesador dando vueltas. Es el mismo criterio que el sondeo de
                // `github.rs`.
                std::thread::sleep(Duration::from_millis(20));
            }
            // Se perdio la pista del `git` que ya estaba corriendo. SE LE MATA
            // ANTES DE VOLVER, que es lo que faltaba: sin el `kill` se salia del
            // bucle dejando vivo un proceso al que ya nadie va a esperar, o sea
            // un huerfano por cada fallo — y este proyecto ya pago una ronda por
            // dejar `git rev-parse` sueltos en la maquina del usuario.
            //
            // El texto dice lo que paso y no "git no esta instalado": `git`
            // ARRANCO, y lo que fallo fue el sondeo. Ninguno de los dos llamantes
            // lo lleva a la pantalla —`is_usable_within` lo colapsa a `false` y
            // `uncommitted_changes` a `None`, y las dos son la respuesta
            // correcta— pero un `source` que miente es una traza que manda a
            // buscar donde no esta en cuanto alguien lo lea o lo propague.
            //
            // Y NO se reanuda el sondeo, por lo mismo que en `github::run`:
            // `try_wait` va con `WNOHANG` y una llamada que no bloquea no puede
            // dar `EINTR`. MEDIDO: 0 de 239.385 con la tormenta viva (456.464
            // senales entregadas). Ver el barrido en `jira::Uninterrupted`.
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(drain_out);
                drop(drain_err);
                return Err(WorktreeError::GitMissing {
                    source: lost_track_of(args, &e.to_string()),
                });
            }
        }
    }
}

/// Vacia una tuberia en un hilo, que es lo que impide que el hijo se bloquee
/// escribiendo cuando la salida SI se captura. Misma forma que `github::drain`, y
/// no se comparte porque cada modulo es dueño de como habla con SU proceso: sacar
/// esto a un sitio comun cruzaria la frontera entre `worktree.rs` y `github.rs`
/// por una comodidad de cuatro lineas.
///
/// Un fallo de lectura degrada a lo que llevara leido: quedarse sin la salida no
/// puede costar un panico dentro de una accion del usuario.
fn drain(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Como se cuenta que se perdio la pista de un `git` QUE YA ESTABA CORRIENDO.
///
/// Es una funcion y no un `format!` suelto dentro del brazo para que el test ate
/// ESTE texto —el de produccion— en vez de un literal copiado a mano: un test
/// que copia el literal no ata nada, porque cambiar el codigo lo deja verde.
fn lost_track_of(args: &[&str], source: &str) -> String {
    format!("lost track of git {}: {}", args.join(" "), source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_git_child_is_not_reported_as_git_being_missing() {
        // El brazo `Err` del sondeo de `status_within` decia lo mismo que un
        // `git` que no esta instalado: `GitMissing { source: e.to_string() }`,
        // o sea "cannot run git: <errno>. Install git and make sure it is on
        // your PATH". Pero `git` ARRANCO —el `spawn` ya habia salido bien— y lo
        // que fallo fue nuestro sondeo. Aqui no llega a la pantalla porque el
        // unico llamante lo colapsa a `false`, pero un `source` que miente es
        // una traza que manda a buscar donde no esta.
        //
        // Se ata el TEXTO que ese brazo compone, que es lo que lo distingue del
        // fallo de lanzamiento.
        let lost = WorktreeError::GitMissing {
            // LA FUNCION DE PRODUCCION, no un literal copiado: si el texto
            // cambia, cambia aqui.
            source: lost_track_of(&["rev-parse", "--git-dir"], "no child processes"),
        }
        .to_string();
        assert!(lost.contains("lost track of git rev-parse --git-dir"), "{}", lost);
        assert!(lost.contains("no child processes"), "{}", lost);

        // SONDA DE CONTROL: el `git` que de verdad NO se pudo lanzar sigue
        // diciendo lo suyo, y NO dice "lost track". Sin esto, un texto que
        // dijera siempre lo mismo pasaria la asercion de arriba.
        let missing = WorktreeError::GitMissing {
            source: "No such file or directory (os error 2)".into(),
        }
        .to_string();
        assert!(missing.contains("Install git"), "{}", missing);
        assert!(!missing.contains("lost track"), "{}", missing);
    }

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

    /// Un repo desechable QUE SE RECOGE SOLO.
    ///
    /// Lleva dentro el `Scratch` —o sea el directorio PADRE— y no solo la ruta
    /// del repo, porque los worktrees son HERMANOS de este: recoger unicamente el
    /// repo dejaria los worktrees al lado. Con el padre dentro del guarda se van
    /// los dos de una vez.
    ///
    /// Se comporta como la ruta del repo (`Deref`) para que los tests sigan
    /// escribiendose igual; lo que cambia es que ahora hay ALGUIEN que lo borra.
    struct ScratchRepo {
        _dir: crate::testtmp::Scratch,
        repo: PathBuf,
    }

    impl std::ops::Deref for ScratchRepo {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.repo
        }
    }

    impl AsRef<std::path::Path> for ScratchRepo {
        fn as_ref(&self) -> &std::path::Path {
            &self.repo
        }
    }

    /// Repo desechable con un commit, en un temporal y NUNCA en un repo del
    /// usuario. El nombre lo da el llamante, y cuelga de la raiz UNICA del
    /// proceso (ver `testtmp`), asi que dos `cargo test` simultaneos no se pisan
    /// y lo que quede tras un panic se recoge en el arranque siguiente.
    fn scratch_repo(name: &str) -> ScratchRepo {
        let dir = crate::testtmp::Scratch::new("wt-tests");
        let root = dir.join(name);
        let _ = std::fs::create_dir_all(&root);
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            let _ = Command::new("git").arg("-C").arg(&root).args(&args).output();
        }
        ScratchRepo {
            _dir: dir,
            repo: root,
        }
    }

    #[test]
    fn the_pull_brings_the_commit_that_landed_on_the_remote() {
        // LA MITAD POSITIVA, Y ES LA QUE DA SENTIDO A LAS GUARDAS: en condiciones
        // buenas el repo TIENE que quedarse con el commit nuevo. Sin esto, un
        // `pull_base` que devolviera `Skipped` siempre pasaria el test de las
        // guardas — y el usuario seguiria con el repo viejo, que es el defecto que
        // esto viene a cerrar.
        //
        // Se monta un remoto DE VERDAD y se le mete un commit por fuera, que es
        // exactamente lo que hace GitHub al mergear un Pull Request.
        let dir = crate::testtmp::Scratch::new("wt-pull-ok");
        let bare = dir.join("remote.git");
        let repo = dir.join("repo");
        let otro = dir.join("otro");
        let git = |cwd: &std::path::Path, args: &[&str]| {
            Command::new("git").arg("-C").arg(cwd).args(args).output()
        };
        if Command::new("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&bare)
            .output()
            .is_err()
        {
            return;
        }
        let _ = std::fs::create_dir_all(&repo);
        let _ = Command::new("git")
            .args(["clone", "-q"])
            .arg(&bare)
            .arg(&repo)
            .output();
        for a in [
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
            vec!["push", "-q", "origin", "main"],
        ] {
            let _ = git(&repo, &a);
        }

        // OTRO clon mete un commit en el remoto: es lo que pasa cuando el merge
        // ocurre en GitHub y no en la maquina del usuario.
        let _ = Command::new("git")
            .args(["clone", "-q"])
            .arg(&bare)
            .arg(&otro)
            .output();
        for a in [
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "el merge de la story"],
            vec!["push", "-q", "origin", "main"],
        ] {
            let _ = git(&otro, &a);
        }

        // SONDA DE CONTROL: antes del pull, el repo NO lo tiene. Sin esta mitad,
        // encontrarlo despues no distinguiria "lo trajo el pull" de "ya estaba".
        let antes = String::from_utf8_lossy(
            &git(&repo, &["log", "--oneline"]).expect("git log").stdout,
        )
        .to_string();
        if antes.contains("el merge de la story") {
            // Sin remoto utilizable el montaje no vale; el resto de la suite cubre
            // la parte pura.
            return;
        }

        assert_eq!(pull_base(&repo), Pulled::Ok, "el repo estaba limpio y en main");

        let despues = String::from_utf8_lossy(
            &git(&repo, &["log", "--oneline"]).expect("git log").stdout,
        )
        .to_string();
        assert!(
            despues.contains("el merge de la story"),
            "el commit que aterrizo en el remoto tiene que estar ahora en el repo: \
             sin el, `p` abre la sesion de despliegue sobre codigo viejo:\n{}",
            despues
        );
    }

    #[test]
    fn the_pull_is_skipped_when_the_tree_is_dirty_or_you_are_elsewhere() {
        // LAS DOS GUARDAS, medidas con git DE VERDAD y cada una por separado.
        //
        // `pull_base` toca el arbol de trabajo del usuario, que es de las pocas
        // cosas que este proyecto no hace sin mirar antes: sobre otra rama la
        // mezclaria con la base, y sobre un arbol sucio git puede abortar a mitad
        // o dejar conflictos que el usuario no pidio. Mismo criterio que `w`, que
        // se niega a borrar un worktree con trabajo dentro.
        //
        // Se comprueba que devuelve `Skipped` Y CON SU MOTIVO: las dos causas se
        // cuentan distinto en la barra, y un `Skipped` mudo dejaria al usuario sin
        // saber que arreglar.
        let repo = scratch_repo("wt-pull-guards");

        // 1. EN OTRA RAMA.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&*repo)
            .args(["checkout", "-q", "-b", "feat/otra"])
            .output();
        match pull_base(&repo) {
            Pulled::Skipped(why) => assert!(
                why.contains("feat/otra"),
                "el motivo tiene que NOMBRAR la rama, que es lo accionable: {}",
                why
            ),
            otro => panic!("en otra rama no se toca el arbol: {:?}", otro),
        }

        // 2. DE VUELTA EN LA BASE, PERO SUCIA.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&*repo)
            .args(["checkout", "-q", "main"])
            .output();
        std::fs::write(repo.join("sin-commitear.txt"), "trabajo del usuario").expect("escribir");
        match pull_base(&repo) {
            Pulled::Skipped(why) => assert!(
                why.contains("uncommitted"),
                "el motivo tiene que decir que hay trabajo sin commitear: {}",
                why
            ),
            otro => panic!("con el arbol sucio no se toca nada: {:?}", otro),
        }

        // Y EL FICHERO SIGUE AHI, que es lo que de verdad se protege: el resultado
        // se puede contar mal, pero el trabajo del usuario no se puede perder.
        assert!(
            repo.join("sin-commitear.txt").exists(),
            "el trabajo sin commitear no se toca NUNCA"
        );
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
    fn a_worktree_the_user_deleted_by_hand_is_rebuilt_and_not_announced_as_reused() {
        // LA INSTRUCCION DE B1, MEDIDA. ckan le ofrece al usuario `restore it or
        // press s` cuando le borran el worktree de una story publicada, y la ayuda
        // promete que `s` "rebuilds the worktree for you". Una instruccion que no
        // funciona es peor que ninguna instruccion, asi que hay que ejecutarla
        // contra git DE VERDAD.
        //
        // Y no funcionaba. Un `rm -rf` deja el worktree REGISTRADO en git —sigue
        // saliendo en `worktree list --porcelain`, con una linea `prunable`— asi
        // que las dos mitades de `ensure_for_key` fallaban:
        //
        //   - `worktree_branch` lo encontraba y devolvia `reused: true` con una
        //     RUTA QUE NO EXISTE. La sesion arrancaba con `cd` a un directorio
        //     borrado y el polling de reviews no volvia nunca;
        //   - y si se hubiera intentado crear, `git worktree add <path> <branch>`
        //     tampoco valia: MEDIDO, `fatal: '...' is a missing but already
        //     registered worktree; use 'add -f' to override, or 'prune' or
        //     'remove' to clear`.
        //
        // Es ademas el caso NORMAL, no uno raro: publicar es lo ultimo que hace la
        // sesion, la ayuda sugiere borrar el worktree, y B1 existe precisamente
        // porque el usuario lo borra.
        let repo = scratch_repo("wt-deleted-by-hand");
        let Ok(first) = ensure_for_key(&repo, "RM-9") else {
            return;
        };
        // SONDA DE CONTROL: se creo de verdad antes de borrarlo. Sin esto, un
        // `ensure_for_key` que no creara nada pasaria todo lo de abajo.
        assert!(first.path.is_dir(), "sonda: {}", first.path.display());

        // Y AHORA SE BORRA A MANO, que es lo que hace el usuario: sin `git
        // worktree remove`, porque el que borra no sabe que git lleva un registro.
        std::fs::remove_dir_all(&first.path).expect("el worktree es del test");
        assert!(!first.path.is_dir(), "borrado de verdad");

        // SE SIGUE LA INSTRUCCION.
        let again = match ensure_for_key(&repo, "RM-9") {
            Ok(w) => w,
            Err(e) => panic!("`s` tiene que poder rehacerlo: {}", e),
        };

        // 1. EL DIRECTORIO VUELVE A EXISTIR. Es lo unico que devuelve el polling:
        //    `gh` se lanza con `current_dir` puesto ahi, y sin directorio el ciclo
        //    siguiente volveria a pararse en el mismo sitio.
        assert!(
            again.path.is_dir(),
            "la instruccion promete recrear el worktree: {}",
            again.path.display()
        );
        assert_eq!(again.path, first.path, "y en la misma ruta");
        // 2. Y ES UN WORKTREE DE GIT, no un directorio vacio: `is_clean` y `push`
        //    hablan git ahi dentro.
        assert_eq!(
            worktree_branch(&repo, &again.path).ok().flatten(),
            Some("feat/rm-9".to_string()),
            "tiene que ser un worktree de verdad, en su rama"
        );
        // 3. Y NO SE ANUNCIA COMO REUTILIZADO: no se reutilizo nada, se rehizo.
        //    Un nombre no puede mentir sobre su efecto, y la confirmacion que ve
        //    el usuario sale de este campo.
        assert!(
            !again.reused,
            "un worktree que hubo que rehacer no es un worktree reutilizado"
        );

        let _ = remove(&repo, &again);
    }

    #[test]
    fn a_hollowed_out_worktree_is_rebuilt_and_never_announced_as_reused() {
        // EL MAYOR M1, CONTRA GIT DE VERDAD. La clase que el test de arriba NO
        // cubre: alli se borra el directorio ENTERO, y aqui se borra solo su
        // CONTENIDO. Pasa cuando el usuario vacia la carpeta en vez de quitarla,
        // cuando se desmonta el disco —el mountpoint queda como directorio
        // vacio— o cuando un `rm -rf` se interrumpe.
        //
        // Lo que pasaba, MEDIDO: `is_dir()` decia `true`, `worktree list
        // --porcelain` SEGUIA registrandolo (con una linea `prunable` que nadie
        // leia) y `ensure_for_key` contestaba `reused: true` sobre un hueco desde
        // el que `git status` responde `fatal: not a git repository`. `press s`
        // no rescataba nada: devolvia la misma ruta inservible.
        let repo = scratch_repo("wt-hollowed-out");
        let Ok(first) = ensure_for_key(&repo, "RM-9") else {
            return;
        };
        assert!(first.path.is_dir(), "sonda: {}", first.path.display());
        assert!(is_usable(&first.path), "sonda: y usable antes de vaciarlo");

        // SE VACIA, dejando la carpeta. Es `rm -rf wt/* wt/.git`.
        let Ok(entries) = std::fs::read_dir(&first.path) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
        // SONDA DEL FIXTURE: el hueco es el que dice ser, y las dos fuentes
        // DISCREPAN — que es justo la raiz del defecto.
        assert!(first.path.is_dir(), "la carpeta SIGUE ahi");
        assert!(!first.path.join(".git").exists(), "y sin `.git`");
        assert!(
            worktree_branch(&repo, &first.path).ok().flatten().is_some(),
            "git SIGUE registrandolo: es la fuente que discrepa del disco"
        );
        assert!(!is_usable(&first.path), "y ya no es un worktree usable");

        // SE SIGUE LA INSTRUCCION.
        let again = match ensure_for_key(&repo, "RM-9") {
            Ok(w) => w,
            Err(e) => panic!("`s` tiene que poder rehacerlo: {}", e),
        };
        assert_eq!(again.path, first.path, "en la misma ruta");
        assert!(
            is_usable(&again.path),
            "y usable de verdad, no solo existiendo: {}",
            again.path.display()
        );
        assert_eq!(
            worktree_branch(&repo, &again.path).ok().flatten(),
            Some("feat/rm-9".to_string()),
            "un worktree de git, en su rama"
        );
        // Y NO SE ANUNCIA COMO REUTILIZADO: no se reutilizo nada. Es el campo del
        // que sale lo que la barra le dice al usuario, y un nombre no puede
        // mentir sobre su efecto.
        assert!(
            !again.reused,
            "un hueco que hubo que rehacer no es un worktree reutilizado"
        );

        let _ = remove(&repo, &again);
    }

    #[test]
    fn a_directory_with_someone_elses_files_is_never_deleted_to_make_room() {
        // LA SONDA DE CONTROL del arreglo de arriba, por el lado que puede
        // destruir. Rehacer un hueco implica quitarlo de en medio, y eso NO puede
        // convertirse en un `rm -rf` de lo que haya: si el directorio lleva
        // ficheros dentro, son del usuario y ckan no los ha creado.
        //
        // La salvaguarda es `remove_dir`, que falla si no esta vacio, y este test
        // es lo que la mantiene: con un `remove_dir_all` el codigo compilaria
        // igual y se llevaria el trabajo por delante en silencio.
        let repo = scratch_repo("wt-not-empty-not-ours");
        let Ok(main) = main_worktree(&repo) else {
            return;
        };
        let path = path_for_slug(&main, &slug_for_key("RM-9"));
        if std::fs::create_dir_all(&path).is_err() {
            return;
        }
        let mine = path.join("cosas-del-usuario.txt");
        if std::fs::write(&mine, "trabajo sin commitear").is_err() {
            return;
        }
        // SONDA: no es un worktree usable, o sea que cae por el camino nuevo y no
        // por el de reutilizar.
        assert!(!is_usable(&path), "sonda: git no puede trabajar ahi");

        match ensure_for_key(&repo, "RM-9") {
            Err(WorktreeError::PathOccupied { path: p }) => assert_eq!(p, path),
            other => panic!("lo que ocupa la ruta se dice con su mensaje: {:?}", other),
        }
        // Y LO QUE HABIA SIGUE AHI, con su contenido: es lo unico que este test
        // existe para proteger.
        assert_eq!(
            std::fs::read_to_string(&mine).ok().as_deref(),
            Some("trabajo sin commitear"),
            "ckan NUNCA borra ficheros que no ha creado el"
        );

        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn something_that_is_not_a_directory_in_the_way_still_says_what_to_do() {
        // LA SONDA DE CONTROL del arreglo de arriba, por el lado que ese arreglo
        // podia romper. Reconocer el worktree pasa a decidirse con `is_dir` en vez
        // de con `exists`, y sin esta segunda comprobacion un FICHERO en la ruta
        // se colaba hasta `git worktree add`, que contesta `fatal: '...' already
        // exists` —MEDIDO— y no dice ni que es lo que estorba ni que hacer con
        // ello. `PathOccupied` si lo dice.
        let repo = scratch_repo("wt-file-in-the-way");
        let Ok(main) = main_worktree(&repo) else {
            return;
        };
        let path = path_for_slug(&main, &slug_for_key("RM-9"));
        if std::fs::write(&path, "no soy un worktree").is_err() {
            return;
        }

        match ensure_for_key(&repo, "RM-9") {
            Err(WorktreeError::PathOccupied { path: p }) => assert_eq!(p, path),
            other => panic!("lo que ocupa la ruta se dice con su mensaje: {:?}", other),
        }
        // Y NO SE TOCA lo que habia: podria ser trabajo del usuario.
        assert_eq!(
            std::fs::read_to_string(&path).ok(),
            Some("no soy un worktree".to_string()),
            "ckan no borra lo que no creo"
        );

        let _ = std::fs::remove_file(&path);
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
            .arg(&*repo)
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

    /// Un repo desechable con su remoto BARE al lado. Nunca se empuja a un
    /// remoto de verdad: todo vive en un temporal del proceso.
    ///
    /// Devuelve el GUARDA del repo, no su ruta: el bare es hermano suyo, asi que
    /// los dos cuelgan del mismo `Scratch` y se recogen juntos. Si aqui se
    /// devolviera la ruta pelada, el guarda moriria al salir de esta funcion y el
    /// test trabajaria sobre un directorio ya borrado.
    fn scratch_repo_with_bare(name: &str) -> Option<(ScratchRepo, PathBuf)> {
        let repo = scratch_repo(name);
        let bare = repo.with_extension("git");
        let _ = std::fs::remove_dir_all(&bare);
        let ok = Command::new("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&bare)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            return None;
        }
        let bare_str = bare.to_string_lossy().into_owned();
        for args in [
            vec!["remote", "add", "origin", &bare_str],
            vec!["push", "-q", "-u", "origin", "main"],
        ] {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&*repo)
                .args(&args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !ok {
                return None;
            }
        }
        Some((repo, bare))
    }

    #[test]
    fn a_worktree_with_untracked_work_is_not_clean() {
        // Un fichero SIN SEGUIR cuenta como sucio, y eso es lo que se quiere:
        // no entraria en el PR, y decirle al usuario que su trabajo esta dentro
        // cuando se queda fuera seria un aviso que miente.
        let repo = scratch_repo("wt-clean");
        // SONDA DE CONTROL: recien creado esta limpio. Sin esto, un `is_clean`
        // que dijera "sucio" siempre pasaria la mitad de abajo sin medir nada.
        let Ok(true) = is_clean(&repo) else {
            // Sin git utilizable no hay nada que comprobar.
            return;
        };
        std::fs::write(repo.join("nuevo.txt"), "sin anadir").expect("el test escribe su fichero");
        assert_eq!(is_clean(&repo).ok(), Some(false), "un untracked ensucia");

        // Y un cambio ya seguido tambien, que es el caso mas obvio.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&*repo)
            .args(["add", "nuevo.txt"])
            .output();
        assert_eq!(is_clean(&repo).ok(), Some(false));
    }

    #[test]
    fn a_pushed_branch_reaches_the_remote_and_stops_counting_as_unpushed() {
        // El push es DE VERDAD, contra un bare local. Y se comprueba EN EL BARE:
        // que `git push` salga con 0 no prueba que el commit este alli.
        let Some((repo, bare)) = scratch_repo_with_bare("wt-push") else {
            return;
        };
        for args in [
            vec!["checkout", "-q", "-b", "feat/rm-9"],
            vec!["commit", "-q", "--allow-empty", "-m", "el trabajo"],
        ] {
            let _ = Command::new("git").arg("-C").arg(&*repo).args(&args).output();
        }

        // Antes del push: la rama no existe en el remoto, asi que TODO esta sin
        // empujar. Es ademas la sonda de control del assert de abajo.
        assert_eq!(has_unpushed(&repo, "feat/rm-9"), Some(true));
        let log_before = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args(["log", "--oneline", "feat/rm-9"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(!log_before, "el remoto no puede conocer la rama todavia");

        assert!(push_branch(&repo, "feat/rm-9").is_ok());

        let log = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args(["log", "--oneline", "feat/rm-9"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        assert!(log.contains("el trabajo"), "el commit no llego: {:?}", log);

        // Y ya no queda nada por empujar: es lo que distingue "se subio trabajo"
        // de "ya estaba todo alla".
        assert_eq!(has_unpushed(&repo, "feat/rm-9"), Some(false));

        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn a_push_never_lands_on_the_main_branch_of_the_remote() {
        // EL FALLO MAS GRAVE DE T12, reproducido. Con `push.default = upstream`
        // —la configuracion GLOBAL del usuario— un `git push -u origin
        // feat/vt-70` no crea esa rama en el remoto: manda sus commits al
        // UPSTREAM de la rama, que es `origin/main` porque la rama se creo desde
        // ahi. MEDIDO sobre un bare desechable: el commit de la story acababa en
        // `refs/heads/main` del remoto y `feat/vt-70` no existia. En un repo de
        // verdad eso es escribir en la rama principal del equipo.
        //
        // Este test pone esa MISMA configuracion en el repo desechable: sin
        // ella, el push funcionaria por casualidad y el test no mediria nada.
        let Some((repo, bare)) = scratch_repo_with_bare("wt-push-upstream") else {
            return;
        };
        for args in [
            vec!["config", "push.default", "upstream"],
            vec!["checkout", "-q", "-b", "feat/rm-9", "--track", "origin/main"],
            vec!["commit", "-q", "--allow-empty", "-m", "el trabajo"],
        ] {
            let _ = Command::new("git").arg("-C").arg(&*repo).args(&args).output();
        }
        let main_before = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();

        assert!(push_branch(&repo, "feat/rm-9").is_ok());

        // La rama existe EN EL REMOTO con su nombre.
        let branch = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args(["rev-parse", "refs/heads/feat/rm-9"])
            .output()
            .map(|o| (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned()))
            .unwrap_or((false, String::new()));
        assert!(branch.0, "feat/rm-9 tiene que existir en el remoto");

        // Y `main` del remoto NO SE HA MOVIDO. Es la mitad que importa: sin
        // esto, un push que creara la rama Y ADEMAS pisara main pasaria.
        let main_after = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        assert_eq!(
            main_before, main_after,
            "el push no puede tocar la rama principal del remoto"
        );
        assert_ne!(
            branch.1.trim(),
            main_after.trim(),
            "el commit de la story no puede estar en main"
        );

        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn the_base_branch_is_asked_to_the_remote_and_never_hardcoded() {
        // La decision explicita de T12: la base del PR se PREGUNTA. Un repo cuya
        // principal se llama `trunk` tiene que dar `trunk`, no `main`. Cablear
        // `main` convertiria un supuesto medido en dos repos en una ley.
        let repo = scratch_repo("wt-base");
        let ok = Command::new("git")
            .arg("-C")
            .arg(&*repo)
            .args(["branch", "-M", "trunk"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        // Sin `origin/HEAD` se cae a los nombres habituales, y ninguno existe
        // aqui: se devuelve el primero para que el error de git nombre lo que se
        // buscaba. Con `origin/HEAD` puesto, manda el remoto.
        let head = format!("refs/remotes/{}/trunk", REMOTE);
        for args in [
            vec!["update-ref", &head, "HEAD"],
            vec![
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        ] {
            let _ = Command::new("git").arg("-C").arg(&*repo).args(&args).output();
        }
        assert_eq!(base_branch(&repo), "trunk");
    }

    #[test]
    fn a_git_that_hangs_does_not_hang_the_interface() {
        // EL TOPE DE `is_usable`, MEDIDO. La ruta que se le pregunta puede dejar a
        // git colgado —un disco lento, un FUSE que no contesta, un `include` que no
        // se resuelve— y ahi `output()` espera SIN LIMITE con la TUI congelada: el
        // bucle de eventos no vuelve hasta que el refresco termina.
        //
        // Lo que se mide es el cuelgue CORTABLE, que es lo que el tope cubre de
        // verdad: un proceso en estado `D` por una I/O de disco de red no se puede
        // matar ni con `SIGKILL`, y ahi lo unico que esto consigue es dejar de
        // esperarle. Ver `USABLE_TIMEOUT`.
        //
        // SE MIDE `is_usable_within`, QUE ES LA FUNCION DE PRODUCCION, y no el
        // runner por separado: con el tope cableado dentro de `is_usable`, una
        // mutacion que se lo quitaba —volver a `status_ok`— no rompia nada, porque
        // el unico test del tope llamaba al runner directamente y no pasaba por el
        // cable entre los dos. MEDIDO como mutacion superviviente. El tope se pasa
        // suelto solo para no alargar la suite un segundo por vuelta.
        //
        // Y SE CUELGA A GIT DE VERDAD, sin `git` falso en el `PATH`: la suite corre
        // en HILOS del mismo proceso y tocar el entorno lo verian todos los tests a
        // la vez. La forma es un `include.path` del config que apunta a un FIFO que
        // nadie abre para escribir: git lo lee al arrancar —antes de contestar
        // `rev-parse`— y se queda ahi. MEDIDO: `timeout 5 git rev-parse --git-dir`
        // devuelve 124.
        //
        // Se prefiere a un disco de red o a un FUSE colgado, que es el escenario
        // real: montar uno dejaria un punto de montaje colgado en la maquina del
        // usuario si el test muriera a mitad, y un test que puede dejar basura es
        // peor que ninguno. El FIFO se va con el directorio.
        let repo = scratch_repo("wt-hang");
        let fifo = repo.join(".git").join("hangcfg");
        if !make_fifo(&fifo) {
            // Sin FIFO no hay forma de colgar a git aqui, y un test que no puede
            // medir lo que dice no afirma nada: se sale en vez de pasar en falso.
            return;
        }
        let cfg = repo.join(".git").join("config");
        let Ok(sane_config) = std::fs::read_to_string(&cfg) else {
            return;
        };
        let hung_config = format!("{}[include]\n\tpath = {}\n", sane_config, fifo.display());
        if std::fs::write(&cfg, hung_config).is_err() {
            return;
        }
        // SONDA DE QUE EL MONTAJE CUELGA DE VERDAD: sin esto, un `include` que git
        // ignorase haria que la funcion contestara enseguida y el test pasaria sin
        // haber medido ningun tope. Es la trampa del fixture, que ya ha caido seis
        // veces.
        let limit = Duration::from_millis(300);
        let t = Instant::now();
        let hung = is_usable_within(&repo, limit);
        let took = t.elapsed();

        // 1. VUELVE, y no se queda esperando a git. El margen es generoso a
        //    proposito: lo que seria un fallo es colgarse para siempre, no tardar
        //    unos milisegundos mas en el sondeo.
        assert!(
            took < Duration::from_secs(5),
            "un git colgado tiene que cortarse por el tope, no esperarle: {:?}",
            took
        );
        // 2. SONDA DE QUE EL MONTAJE COLGABA: si git hubiera contestado enseguida,
        //    esto habria vuelto antes del tope y el test estaria midiendo un git
        //    sano, o sea nada. Es la trampa del fixture: un test que no puede
        //    fallar no mide.
        assert!(
            took >= limit,
            "sonda: el git de este repo tiene que estar COLGADO, o el tope no se \
             estaria midiendo: {:?}",
            took
        );
        // 3. Y AGOTAR EL TOPE ES `false`, no `true`: un worktree del que git no
        //    consigue decir nada no es un sitio desde el que preguntarle a `gh` por
        //    un review. Contestar que si mandaria al polling a gastar un proceso
        //    contra la ruta colgada, que es justo lo que esto evita.
        assert!(
            !hung,
            "el tope agotado no puede pasar por worktree usable"
        );

        // 4. Y EL CABLE: `is_usable`, que es la que llama el polling, tiene que
        //    heredar el tope. Lo de arriba mide `is_usable_within` con un tope
        //    corto; si `is_usable` no pasara por ella —volviendo a `status_ok`, la
        //    mutacion que probe— se colgaria igual y lo de arriba seguiria verde.
        //
        //    SE MIDE EN OTRO HILO, y no llamandola aqui, porque el fallo de esta
        //    afirmacion es COLGARSE: llamada en linea, la version rota no llega
        //    nunca a la asercion y el test se queda pendiente para siempre en vez
        //    de ponerse rojo. MEDIDO al probar la mutacion —el `cargo test` no
        //    volvio y dejo dos `git rev-parse` colgados—, que es exactamente el
        //    sintoma que el tope evita en la TUI. Un test que se cuelga es peor que
        //    uno que falla, asi que el hilo se SUELTA y lo que se afirma es si
        //    contesto a tiempo.
        //
        //    El margen sobre `USABLE_TIMEOUT` es para no depender del reloj de la
        //    maquina: lo que se afirma es que VUELVE, no cuanto tarda.
        // La RUTA al hilo, no el guarda: el borrado tiene que quedarse en este
        // hilo, que es el que sabe cuando el test acaba. Mandar el guarda dejaria
        // el directorio a merced de un hilo que ademas se SUELTA a proposito.
        let repo_for_thread = repo.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(is_usable(&repo_for_thread));
        });
        let answered = rx.recv_timeout(USABLE_TIMEOUT * 5);
        // Y EL CEBO SE SUELTA ANTES DE AFIRMAR NADA. Si esta asercion se pusiera
        // roja —o sea, si `is_usable` NO tuviera tope— su `git` seguiria bloqueado
        // en el FIFO, sobreviviria al proceso de test y acabaria reparentado a
        // `init` en la maquina del usuario. MEDIDO probando la mutacion: quedaban
        // `git rev-parse` huerfanos que hubo que matar a mano.
        //
        // SE DESBLOQUEA ABRIENDO EL OTRO EXTREMO DEL FIFO, y no borrandolo: un
        // lector ya bloqueado en el `open` retiene el inodo, asi que `remove_file`
        // no le llega —MEDIDO: el huerfano seguia ahi—. Abriendo para escribir, el
        // `open` del lector completa, lee vacio y termina.
        //
        // Y ESA APERTURA VA EN OTRO HILO QUE SE SUELTA, que es la otra mitad: un
        // `open` de escritura sobre un FIFO se bloquea hasta que haya lector, asi
        // que en el caso VERDE —donde el tope ya mato a git y no queda lector— el
        // que se quedaria colgado seria el test. MEDIDO: con la apertura en linea
        // el `cargo test` no volvia. Soltando el hilo, el caso verde no espera a
        // nadie y el rojo desbloquea a su git.
        //
        // Una prueba que puede dejar basura no se deja al azar del resultado, y
        // por eso esto va ANTES del `assert` y no despues.
        let fifo_for_thread = fifo.clone();
        std::thread::spawn(move || {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(&fifo_for_thread);
        });
        // Un respiro para que ese hilo llegue al `open` antes de retirar el FIFO:
        // si se borrase primero, el lector bloqueado seguiria con su inodo y este
        // hilo abriria una ruta que ya no existe.
        std::thread::sleep(Duration::from_millis(50));
        let _ = std::fs::remove_file(&fifo);
        let _ = std::fs::write(&cfg, sane_config);
        assert_eq!(
            answered.ok(),
            Some(false),
            "`is_usable` tiene que heredar el tope de `is_usable_within` y contestar \
             que no es usable; si no contesta, el polling se cuelga con la TUI \
             congelada"
        );

        // 5. SONDA DE CONTROL: LA MISMA funcion sobre un repo sano contesta que si
        //    y vuelve enseguida. Sin esto, un `is_usable` que devolviera `false`
        //    siempre pasaria todo lo de arriba.
        let sane = scratch_repo("wt-hang-control");
        let t = Instant::now();
        let ok = is_usable_within(&sane, limit);
        let took_sane = t.elapsed();
        assert!(ok, "sonda: un repo sano tiene que ser usable");
        assert!(
            took_sane < limit,
            "sonda: y sin esperar al tope: {:?}",
            took_sane
        );
        assert!(
            is_usable(&sane),
            "sonda: y por la funcion publica tambien, o el cable de arriba pasaria \
             con un `is_usable` que dijera que no siempre"
        );
    }

    /// Un FIFO en esa ruta, o `false` si el sistema no deja crearlo.
    ///
    /// Se hace con `mkfifo` y no con una llamada a libc porque no se anaden
    /// dependencias y la stdlib no lo trae. Que falle no es un error del producto,
    /// asi que se devuelve el hecho en vez de entrar en panico: quien llama decide.
    fn make_fifo(path: &Path) -> bool {
        Command::new("mkfifo")
            .arg(path)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Si el proceso sigue en `/proc`, y en que estado. `None` si ya no esta.
    ///
    /// Se lee el `stat` y no solo la existencia del directorio porque un ZOMBI
    /// SIGUE EN `/proc`: sin mirar el estado, un `kill` sin `wait` —justo una de
    /// las mutaciones que esto tiene que matar— pasaria por "muerto".
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        // El nombre del ejecutable va entre parentesis y puede llevar espacios,
        // asi que el estado es el primer campo DESPUES del ultimo `)`.
        let rest = stat.rsplit_once(')')?.1;
        rest.split_whitespace().next()?.chars().next()
    }

    /// Los `git` vivos que cuelgan de ESTE proceso Y TRABAJAN SOBRE `repo`, por
    /// pid.
    ///
    /// Hace falta buscarlos en `/proc` porque el `Child` vive dentro de
    /// `status_within` y su pid no sale de ahi.
    ///
    /// SE FILTRA POR PADRE **Y POR LA RUTA DEL REPO EN `cmdline`**, y las dos
    /// mitades hacen falta. El padre solo no distingue nada entre tests: los
    /// tests de la suite corren en paralelo DENTRO DEL MISMO PROCESO, asi que el
    /// `git` de cualquier otro test es tambien hijo de `me` y entra por el mismo
    /// sitio. MEDIDO instrumentando a fichero con la mutacion puesta y la suite
    /// completa: en las pasadas que sobrevivian, el pid capturado tenia `cmdline`
    /// VACIA —ya habia terminado, porque era el `git` corto de otro test—
    /// mientras que en las que cazaban era `git -C <repo> rev-parse --git-dir`,
    /// el nuestro. Con el pid equivocado se mira si murio un proceso que nunca
    /// fue el del tope, y eso da verde sin que nadie haya matado nada.
    fn my_git_children_for(repo: &Path) -> Vec<u32> {
        let me = std::process::id();
        let needle = repo.to_string_lossy().into_owned();
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return out;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(pid) = name.parse::<u32>() else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else {
                continue;
            };
            // `(comm)` entre parentesis, y detras el estado y el PPID.
            let Some((head, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            if !head.contains("(git") {
                continue;
            }
            let mut f = rest.split_whitespace();
            let _state = f.next();
            if f.next().and_then(|p| p.parse::<u32>().ok()) != Some(me) {
                continue;
            }
            // Los argumentos van separados por NUL. Que no se pueda leer no es
            // raro —el proceso puede haber terminado entre el `stat` y esto— y
            // significa que no es el nuestro, que sigue bloqueado en el FIFO.
            let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{}/cmdline", pid)) else {
                continue;
            };
            if cmdline.split('\0').any(|a| a == needle) {
                out.push(pid);
            }
        }
        out
    }

    #[test]
    fn the_git_timeout_arm_leaves_no_process_behind() {
        // EL `kill`+`wait` DEL BRAZO DEL TOPE DE `status_within`, ATADO POR SU
        // EFECTO.
        //
        // El comentario de ese brazo dice que sin el queda "un huerfano por cada
        // fallo" y que "este proyecto ya pago una ronda por dejar `git rev-parse`
        // sueltos en la maquina del usuario". Un invariante escrito en un
        // comentario tiene que estar MANTENIDO por alguien, y hasta ahora no lo
        // estaba: MEDIDO, quitando el `kill`+`wait` de ahi la suite entera seguia
        // verde y el `git` quedaba en `/proc` con `stat = S`, o sea VIVO.
        //
        // Se mide por `/proc` y no por el reloj: lo que se afirma es que el
        // proceso NO ESTA, no que la funcion volviera rapido —eso ya lo mide el
        // test del tope, y volver rapido DEJANDO el proceso suelto es exactamente
        // el defecto.
        //
        // El cuelgue es el mismo montaje del test del tope: un `include.path` que
        // apunta a un FIFO que nadie abre para escribir. Ver alli el porque de no
        // usar un `git` falso en el `PATH`.
        //
        // La diferencia con aquel es que aqui no basta con mirar lo que devolvio
        // la funcion: se mira si el PROCESO sigue vivo. Eso obliga a dos cosas que
        // aquel no necesita —identificar el proceso por su REPO y no solo por su
        // padre, y desbloquear el FIFO DESPUES de mirar—, y sin las dos el test se
        // lee como si atara el `kill` sin atarlo. Ver `my_git_children_for` y el
        // hilo del desbloqueo, abajo.
        let repo = scratch_repo("wt-timeout-proc");
        let fifo = repo.join(".git").join("hangcfg");
        if !make_fifo(&fifo) {
            return;
        }
        let cfg = repo.join(".git").join("config");
        let Ok(sane_config) = std::fs::read_to_string(&cfg) else {
            return;
        };
        let hung_config = format!("{}[include]\n\tpath = {}\n", sane_config, fifo.display());
        if std::fs::write(&cfg, hung_config).is_err() {
            return;
        }

        // Los `git` que ya hubiera sobre ESTE repo, para no atribuirnos ninguno.
        // Con el filtro por ruta deberia estar vacio, pero se resta igual: es la
        // diferencia entre "no hay ninguno" y "no miro".
        let before = my_git_children_for(&repo);
        // La llamada va EN OTRO HILO y se le pregunta a `/proc` mientras corre:
        // el pid solo existe mientras el proceso vive, asi que leerlo despues de
        // que `status_within` vuelva seria tarde.
        let repo_for_thread = repo.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            let r = is_usable_within(&repo_for_thread, Duration::from_millis(400));
            let _ = tx.send(r);
        });
        // El pid del `git` colgado, buscado MIENTRAS esta bloqueado en el FIFO.
        let mut hung_pid = None;
        for _ in 0..200 {
            if let Some(p) = my_git_children_for(&repo)
                .into_iter()
                .find(|p| !before.contains(p))
            {
                hung_pid = Some(p);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // EL FIFO SE DESBLOQUEA DESPUES DE MIRAR `/proc`, Y POR SENAL, NO POR
        // RELOJ.
        //
        // Este `git` tiene DOS maneras de morir: que lo mate el brazo del tope
        // —lo unico que este test quiere atar— o que lo desbloqueemos nosotros
        // abriendo el FIFO, tras lo cual termina POR SU CUENTA. Un desbloqueo que
        // pueda adelantarse a la lectura de `/proc` deja el test sin distinguir
        // las dos causas, y da verde sin que nadie haya matado nada.
        //
        // Antes el desbloqueo era un `sleep(1_500)` suelto, o sea que la carrera
        // la decidia la CARGA DE LA MAQUINA. Asi que el hilo espera una SENAL que
        // se manda cuando la medicion ya esta hecha: el orden deja de ser
        // temporal y pasa a ser causal, que es lo que no se degrada con la carga.
        // El gemelo de `github.rs` no necesita esto porque su fixture es
        // `exec sleep 30`, que SOLO puede morir si lo matan.
        //
        // Y EL HILO SE SUELTA, NO SE ESPERA. Un `open` de escritura sobre un FIFO
        // se bloquea hasta que haya lector, asi que en el caso VERDE —donde el
        // tope ya mato a `git` y no queda lector— ese `open` no vuelve nunca:
        // esperar al hilo colgaria el test, y uno que CUELGA es peor que uno que
        // falla porque no da veredicto. MEDIDO: con un `join` aqui la pasada se
        // quedo en "has been running for over 60 seconds" y hubo que matarla a
        // mano. Quien libera ese `open` es el `remove_file` de abajo, igual que en
        // el test del tope.
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let fifo_for_thread = fifo.clone();
        std::thread::spawn(move || {
            // `recv` vuelve tanto con la senal como si el emisor se cae por un
            // panico de la asercion: en los dos casos hay que desbloquear, o el
            // `git` se queda colgado en el FIFO para siempre —justo la basura que
            // este fixture evita—. Por eso se ignora el resultado.
            let _ = unblock_rx.recv();
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(&fifo_for_thread);
        });
        let answered = rx.recv_timeout(Duration::from_secs(10)).ok();
        let _ = h.join();

        // LA MEDICION, AQUI: `is_usable_within` ya volvio y el FIFO sigue sin
        // abrirse, asi que si el `git` no esta es porque LO MATO EL BRAZO DEL
        // TOPE. Se da margen porque entre que la funcion vuelve y el nucleo
        // retira el proceso pasa un instante, y apretar eso seria flaky. Lo que
        // NO se admite es que siga `S`/`R` —vivo— ni `Z` —zombi— cuando el margen
        // se agota.
        let state = hung_pid.map(|pid| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut last = proc_state(pid);
            while last.is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
                last = proc_state(pid);
            }
            last
        });

        // Y AHORA SI, EL DESBLOQUEO. Va antes de afirmar nada para no dejar basura
        // si una asercion se pone roja: en el caso ROJO el `git` sigue vivo
        // esperando en el FIFO y este `open` es lo unico que lo suelta.
        //
        // El respiro es para que el hilo llegue al `open` antes de que retiremos
        // el FIFO; si se borrase primero, abriria una ruta que ya no existe y el
        // `git` se quedaria colgado. Es el mismo respiro y el mismo motivo que en
        // el test del tope.
        let _ = unblock_tx.send(());
        std::thread::sleep(Duration::from_millis(50));
        let _ = std::fs::remove_file(&fifo);
        let _ = std::fs::write(&cfg, sane_config);

        // SONDA DEL FIXTURE: si no se encontro el `git`, este test no ha medido
        // nada y decirlo verde seria pasar en falso.
        let Some(state) = state else {
            panic!("el fixture no llego a colgar ningun `git`: sin proceso al que \
                    mirar, este test no mide el `kill` que dice medir");
        };
        // Y que de verdad salio por el TOPE: `is_usable_within` colapsa el error
        // a `false`, asi que un `true` aqui seria otro camino.
        assert_eq!(
            answered,
            Some(false),
            "el fixture tenia que colgarse y vencer el tope"
        );
        assert_eq!(
            state, None,
            "el `git` del brazo del tope sigue en /proc con estado {:?} DESPUES de \
             que `is_usable_within` volviera y ANTES de que nadie desbloquease el \
             FIFO: un proceso lanzado que se abandona sin `kill`+`wait` queda VIVO \
             o ZOMBI en la maquina del usuario, y este proyecto ya pago una ronda \
             por dejar `git rev-parse` sueltos ahi",
            state
        );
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

    // ---- T14b: la limpieza tras el merge ----

    /// Un worktree recien creado con la rama YA MERGEADA en la principal, que es
    /// el estado en el que la limpieza se ofrece de verdad.
    ///
    /// El merge es REAL (`git merge --no-ff`) y no simulado: `branch -d` se niega
    /// mirando el grafo de commits, asi que una rama que solo *diga* estar mergeada
    /// mediria el caso contrario al que el test cree medir.
    fn merged_worktree(name: &str) -> Option<(ScratchRepo, Worktree)> {
        let repo = scratch_repo(name);
        let wt = ensure_for_key(&repo, "RM-9").ok()?;
        // Un commit dentro del worktree, para que la rama tenga algo que mergear.
        std::fs::write(wt.path.join("hecho.txt"), "trabajo\n").ok()?;
        let git_in = |dir: &Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git_in(&wt.path, &["add", "hecho.txt"]) {
            return None;
        }
        if !git_in(&wt.path, &["commit", "-q", "-m", "trabajo"]) {
            return None;
        }
        // Y se mergea EN LA PRINCIPAL, que es lo que hace que `branch -d` acepte.
        if !git_in(&repo, &["merge", "-q", "--no-ff", "-m", "merge", &wt.branch]) {
            return None;
        }
        Some((repo, wt))
    }

    #[test]
    fn a_worktree_with_uncommitted_work_survives_the_cleanup_and_says_how_many() {
        // EL CRITERIO QUE NO SE PUEDE FINGIR.
        //
        // El worktree esta sucio DE VERDAD —un fichero escrito EN DISCO, no una
        // bandera simulada— y lo que se comprueba es que el directorio SIGUE
        // EXISTIENDO despues de pedir la limpieza. Con un flag simulado, un
        // `remove_for_key` que borrara siempre y solo mirara el flag pasaria este
        // test sin que nada protegiera al usuario.
        let Some((repo, wt)) = merged_worktree("wt-cleanup-dirty") else {
            // Sin git utilizable no hay nada que medir.
            return;
        };
        // SONDA DE CONTROL DEL FIXTURE: antes de ensuciarlo esta limpio. Sin esto,
        // un `uncommitted_changes` que contara siempre >0 pasaria el test de abajo
        // sin haber mirado el fichero que el test escribe.
        assert_eq!(
            uncommitted_changes(&wt.path),
            Some(0),
            "el fixture tenia que arrancar limpio"
        );

        // SUCIO DE VERDAD: dos ficheros, escritos en disco.
        std::fs::write(wt.path.join("a_medias.txt"), "trabajo sin commitear\n")
            .expect("el test escribe su fichero");
        std::fs::write(wt.path.join("otro.txt"), "mas trabajo\n")
            .expect("el test escribe su fichero");

        // EL NUMERO, que es lo que la confirmacion ensena: "2", no "hay cambios".
        assert_eq!(
            uncommitted_changes(&wt.path),
            Some(2),
            "el usuario pidio leer el NUMERO de cambios, no un generico"
        );

        let out = remove_for_key(&repo, &wt.path, &wt.branch);
        let Err(e) = out else {
            panic!(
                "con trabajo sin commitear dentro NO se borra: {} sigue teniendo \
                 ficheros del usuario",
                wt.path.display()
            );
        };
        // LA CAUSA, tipada: sucio no es lo mismo que "no lo se" ni que "ya no
        // esta", y el rojo tiene que distinguirlos.
        let Err::<(), _>(CleanupError::Dirty { changes, ref path }) = Err(e) else {
            panic!("la causa tiene que ser `Dirty`, no otra");
        };
        assert_eq!(changes, 2, "y con el numero dentro");
        assert_eq!(path, &wt.path, "y con la ruta EXACTA");

        // LO QUE DE VERDAD IMPORTA: el directorio SIGUE AHI, y su contenido
        // tambien. Un mensaje correcto sobre un worktree ya borrado no vale nada.
        assert!(
            wt.path.exists(),
            "el worktree NO puede haberse borrado: {}",
            wt.path.display()
        );
        assert!(
            wt.path.join("a_medias.txt").exists(),
            "y el trabajo sin commitear sigue dentro"
        );
        // Y la rama tampoco: quedarse con el worktree y borrarle la rama seria
        // media decision aplicada.
        assert!(
            branch_exists(&repo, &wt.branch).unwrap_or(false),
            "la rama tampoco se toca cuando la limpieza se niega"
        );
        // El mensaje dice EL NUMERO y LA RUTA, que son los dos datos que el usuario
        // pidio leer.
        let msg = CleanupError::Dirty {
            path: wt.path.clone(),
            changes: 2,
        }
        .to_string();
        assert!(msg.contains('2'), "el mensaje dice el numero: {}", msg);
        assert!(
            msg.contains(&wt.path.display().to_string()),
            "y la ruta exacta: {}",
            msg
        );
    }

    #[test]
    fn a_clean_merged_worktree_really_is_removed_from_disk() {
        // LA SONDA DE CONTROL del test de arriba.
        //
        // Sin esta mitad, "no se borro" no distingue "no borro porque estaba
        // sucio" de "no borra NUNCA": un `remove_for_key` que devolviera `Dirty`
        // siempre dejaria aquel test en verde y la tecla no serviria para nada.
        //
        // Se comprueba con `Path::exists()` sobre LA RUTA EXACTA, no con el codigo
        // de salida de git: un codigo no prueba un efecto.
        let Some((repo, wt)) = merged_worktree("wt-cleanup-clean") else {
            return;
        };
        assert!(wt.path.exists(), "sonda: el worktree existe antes");
        assert_eq!(uncommitted_changes(&wt.path), Some(0), "y esta limpio");

        let done = remove_for_key(&repo, &wt.path, &wt.branch)
            .unwrap_or_else(|e| panic!("un worktree limpio y mergeado SI se borra: {}", e));

        assert!(
            !wt.path.exists(),
            "el directorio tenia que desaparecer del disco: {}",
            wt.path.display()
        );
        assert_eq!(done.path, wt.path, "y por la ruta EXACTA que se pidio");
        // LA RAMA LOCAL SE BORRA: esta mergeada, asi que `-d` acepta.
        assert!(
            done.branch_deleted,
            "la rama local de una story mergeada se borra: {:?}",
            done.branch_kept
        );
        assert!(
            !branch_exists(&repo, &wt.branch).unwrap_or(true),
            "y ya no esta en el repo"
        );
    }

    #[test]
    fn an_unmerged_branch_is_kept_and_the_reason_is_named() {
        // LA SEGUNDA NEGATIVA DE GIT, medida: `branch -d` se niega si la rama no
        // esta mergeada, y ckan NO la anula con `-D`. El worktree si se va —esta
        // limpio— pero la rama se queda, y el usuario tiene que ENTERARSE de por
        // que: sin la causa, se queda una rama viva en su repo sin saberlo.
        let repo = scratch_repo("wt-cleanup-unmerged");
        let Ok(wt) = ensure_for_key(&repo, "RM-9") else {
            return;
        };
        // Un commit que NO se mergea en ningun sitio.
        std::fs::write(wt.path.join("solo.txt"), "sin mergear\n")
            .expect("el test escribe su fichero");
        for args in [
            vec!["add", "solo.txt"],
            vec!["commit", "-q", "-m", "sin mergear"],
        ] {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&wt.path)
                .args(&args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !ok {
                return;
            }
        }

        let done = remove_for_key(&repo, &wt.path, &wt.branch)
            .unwrap_or_else(|e| panic!("el worktree limpio se borra igual: {}", e));
        assert!(!wt.path.exists(), "el worktree limpio si se va");
        assert!(
            !done.branch_deleted,
            "`-d` tiene que negarse sobre una rama sin mergear: si esto pasa a \
             `true`, alguien puso `-D` y borro commits del usuario"
        );
        let why = done
            .branch_kept
            .expect("y la causa tiene que viajar, no un generico");
        assert!(
            why.contains("not fully merged"),
            "la causa es la que git dio, no una inventada: {}",
            why
        );
        assert!(
            branch_exists(&repo, &wt.branch).unwrap_or(false),
            "y la rama sigue viva, con sus commits"
        );
    }

    #[test]
    fn removing_a_worktree_that_is_already_gone_is_not_an_ugly_error() {
        // IDEMPOTENCIA: pulsar la tecla dos veces es lo que hace cualquiera cuando
        // no esta seguro de si la primera funciono. La segunda vez tiene que decir
        // "ya no esta", no reventar.
        let Some((repo, wt)) = merged_worktree("wt-cleanup-twice") else {
            return;
        };
        assert!(remove_for_key(&repo, &wt.path, &wt.branch).is_ok(), "la primera si");

        let second = remove_for_key(&repo, &wt.path, &wt.branch);
        let Err(CleanupError::Missing { path }) = second else {
            panic!("la segunda tiene que ser `Missing`, que es 'ya estaba hecho'");
        };
        assert_eq!(path, wt.path);
        let msg = CleanupError::Missing {
            path: wt.path.clone(),
        }
        .to_string();
        assert!(
            msg.contains("already gone"),
            "y el texto lo dice sin sonar a fallo: {}",
            msg
        );
        // LAS TRES CAUSAS SE DISTINGUEN, que es el criterio 8. Se comparan los
        // TEXTOS porque es lo que el usuario lee: dos variantes tipadas distintas
        // que redactaran lo mismo no le servirian de nada.
        let dirty = CleanupError::Dirty {
            path: wt.path.clone(),
            changes: 3,
        }
        .to_string();
        let unknown = CleanupError::Unknown {
            path: wt.path.clone(),
        }
        .to_string();
        assert_ne!(dirty, msg);
        assert_ne!(unknown, msg);
        assert_ne!(dirty, unknown);
        assert!(
            unknown.contains("cannot tell"),
            "'no lo se' no puede leerse como 'no hay nada': {}",
            unknown
        );
    }

    #[test]
    fn the_cleanup_never_passes_force_and_never_deletes_the_remote_branch() {
        // LAS DOS PROHIBICIONES, medidas contra LA LINEA DE COMANDO que
        // `remove_for_key` construye —el fuente de produccion— y no contra un
        // literal copiado a mano, que no ataria nada.
        let src = include_str!("worktree.rs");
        let whole = src
            .split("pub fn remove_for_key")
            .nth(1)
            .and_then(|s| s.split("\n/// La razon que git dio").next())
            .expect("`remove_for_key` tiene que existir");
        // SIN LOS COMENTARIOS. Lo que se mide es la LINEA DE COMANDO que se
        // construye, no lo que el texto explica: los comentarios de esta funcion
        // dicen precisamente *"la rama remota no se toca"*, asi que buscar `push`
        // sobre el cuerpo entero fallaria por la frase que documenta el invariante
        // — un test que se rompe con su propia explicacion no mide el codigo.
        let body: String = whole
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let body = body.as_str();

        // 1. `worktree remove` SIN `--force`. La bandera es exactamente la que
        //    anula la red de git, asi que su ausencia es el invariante.
        assert!(
            body.contains(r#"&["worktree", "remove", &p]"#),
            "la limpieza tiene que invocar `worktree remove` con la ruta y nada \
             mas:\n{}",
            body
        );
        assert!(
            !body.contains("--force"),
            "`--force` ANULA la negativa de git, que es la red gratis de esta \
             operacion. No se pasa NUNCA:\n{}",
            body
        );
        assert!(
            !body.contains(r#""-f""#),
            "ni su forma corta:\n{}",
            body
        );

        // 2. `branch -d` EN MINUSCULA. `-D` no se niega a nada.
        assert!(
            body.contains(r#"&["branch", "-d", branch]"#),
            "la rama se borra con `-d`:\n{}",
            body
        );
        assert!(
            !body.contains(r#""-D""#),
            "`-D` borraria una rama sin mergear, o sea commits del usuario:\n{}",
            body
        );

        // 3. LA REMOTA NO SE TOCA: ni `push --delete`, ni `push -d`, ni el remoto.
        for forbidden in ["push", "--delete", "origin", REMOTE] {
            assert!(
                !body.contains(forbidden),
                "la limpieza no puede nombrar `{}`: la rama remota la comparte el \
                 usuario con su equipo, y GitHub ya ofrece borrarla al mergear:\n{}",
                forbidden,
                body
            );
        }

        // SONDA DE CONTROL de las tres de arriba: `remove` —la otra funcion, la que
        // deshace un arranque fallido— SI pasa `--force` y `-D` a proposito. Si el
        // `split` de arriba se quedara con el fichero entero, o con la funcion
        // equivocada, esta sonda lo caza.
        let other = src
            .split("pub fn remove(repo: &Path, wt: &Worktree)")
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .expect("`remove` tiene que existir");
        assert!(
            other.contains("--force") && other.contains(r#""-D""#),
            "esta sonda existe para demostrar que las comprobaciones de arriba \
             miden el cuerpo que dicen medir:\n{}",
            other
        );
    }

    #[test]
    fn the_cleanup_leaves_the_remote_branch_alone_on_a_real_remote() {
        // LA MISMA PROHIBICION, MEDIDA EN EL EFECTO y no leyendo el fuente: se
        // empuja la rama a un bare local DE VERDAD, se limpia, y se comprueba que
        // la rama SIGUE en el remoto. Un test que solo lee el codigo no cubre que
        // git borre la remota por su cuenta —`push.default`, un `remote.push`
        // configurado— y este proyecto ya midio que la configuracion del usuario
        // cambia lo que un `git push` hace.
        let Some((repo, bare)) = scratch_repo_with_bare("wt-cleanup-remote") else {
            return;
        };
        let Ok(wt) = ensure_for_key(&repo, "RM-9") else {
            return;
        };
        std::fs::write(wt.path.join("hecho.txt"), "trabajo\n").expect("el test escribe");
        let git_in = |dir: &Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git_in(&wt.path, &["add", "hecho.txt"])
            || !git_in(&wt.path, &["commit", "-q", "-m", "trabajo"])
        {
            return;
        }
        if push_branch(&wt.path, &wt.branch).is_err() {
            return;
        }
        // SONDA DE CONTROL: la rama esta en el bare ANTES. Sin esto, un bare que
        // nunca la tuvo pasaria la comprobacion de abajo sin medir nada.
        let remote_ref = format!("refs/heads/{}", wt.branch);
        assert!(
            git_in(&bare, &["show-ref", "--verify", "--quiet", &remote_ref]),
            "la sonda necesita que la rama HAYA llegado al remoto"
        );
        // Y se mergea en la principal para que `-d` acepte borrar la local.
        if !git_in(&repo, &["merge", "-q", "--no-ff", "-m", "merge", &wt.branch]) {
            return;
        }

        let done = remove_for_key(&repo, &wt.path, &wt.branch)
            .unwrap_or_else(|e| panic!("un worktree limpio se limpia: {}", e));
        assert!(done.branch_deleted, "la LOCAL si");
        assert!(
            git_in(&bare, &["show-ref", "--verify", "--quiet", &remote_ref]),
            "LA REMOTA NO: {} tenia que seguir en el bare. Esa la comparte el \
             usuario con su equipo.",
            wt.branch
        );
    }

    #[test]
    fn a_git_that_cannot_answer_never_reports_a_clean_worktree() {
        // UN FALLO DE UN COMANDO EXTERNO NO ES UN VALOR DE NEGOCIO. Si `git status`
        // no contesta, no se sabe si hay trabajo dentro — y colapsar eso en "esta
        // limpio" borraria el trabajo del usuario por un timeout.
        //
        // Se mide sobre una ruta que existe y NO es un repo, que es donde git sale
        // con codigo != 0.
        let dir = crate::testtmp::Scratch::new("wt-cleanup-noanswer");
        let hueco = dir.join("no-es-un-repo");
        std::fs::create_dir_all(&hueco).expect("el test crea su directorio");
        assert_eq!(
            uncommitted_changes(&hueco),
            None,
            "un git que no contesta es `None` —no lo se— y NUNCA `Some(0)`"
        );
        // Y esa ignorancia BLOQUEA el borrado, que es lo que de verdad protege.
        let out = remove_for_key(&hueco, &hueco, "feat/rm-9");
        assert!(
            matches!(out, Err(CleanupError::Unknown { .. })),
            "sin saber lo que hay dentro no se destruye nada"
        );
        assert!(hueco.exists(), "y el directorio sigue ahi");
    }

    #[test]
    fn counting_uncommitted_changes_survives_more_output_than_a_pipe_holds() {
        // EL CASO DE 64 KB, que aqui NO es teorico: `status --porcelain` escribe
        // una linea por ruta, y un worktree con miles de ficheros sin seguir
        // —`node_modules` sin ignorar— pasa del buffer de la tuberia. Sin drenar,
        // el hijo se bloquea escribiendo, nunca termina, y el tope de un segundo
        // deja la interfaz muda en el camino que decide un borrado.
        //
        // 8.000 ficheros dan ~100 KB de salida, MEDIDO: mas del doble del buffer.
        let repo = scratch_repo("wt-cleanup-bigpipe");
        const N: usize = 8_000;
        for i in 0..N {
            if std::fs::write(repo.join(format!("f{:05}.txt", i)), "x").is_err() {
                return;
            }
        }
        let t = Instant::now();
        let n = uncommitted_changes(&repo);
        let elapsed = t.elapsed();
        assert_eq!(
            n,
            Some(N),
            "la cuenta tiene que ser exacta con la tuberia desbordada: si esto \
             fuera `None`, el hijo se bloqueo escribiendo y el tope lo mato"
        );
        // Y sin agotar el tope: si se hubiera bloqueado, esto pasaria del segundo.
        assert!(
            elapsed < USABLE_TIMEOUT,
            "tardo {:?}, o sea que se quedo esperando en vez de drenar",
            elapsed
        );
    }
}


//! Secuencia las operaciones de arranque de una story.
//!
//! FRONTERA: aqui no se dibuja ni se guarda estado propio. Recibe lo que
//! necesita, ejecuta la secuencia y devuelve lo que hizo. Quien tiene el estado
//! (`app.rs`) decide que contar y que persistir.
//!
//! # El orden es la parte importante
//!
//! **worktree -> pane -> transicion**, de menos a mas irreversible. Un worktree
//! se borra con `git worktree remove`, un pane se mata con `kill-pane`, pero una
//! transicion en Jira NO se deshace sin dejar rastro en el changelog de la
//! tarjeta. Lo irreversible va el ultimo.
//!
//! # Que se deshace cuando algo falla a mitad
//!
//! **Se deshace lo LOCAL, nunca lo REMOTO.**
//!
//! | Falla | Que se hace |
//! |---|---|
//! | El worktree | Nada mas que hacer: no se habia creado nada. |
//! | El pane | Se elimina el worktree y NO se llama a Jira. |
//! | La transicion | El worktree y el pane se DEJAN EN PIE, y se avisa. |
//!
//! El ultimo caso es el que parece inconsistente y no lo es: el trabajo local es
//! valido y esta listo para usarse. Destruirlo porque una peticion de red no
//! llego seria convertir un fallo recuperable (mover la tarjeta a mano) en la
//! perdida de un worktree y una sesion que ya estaban bien.

use crate::jira::{JiraClient, JiraError};
use crate::store::Assignment;
use crate::tmux;
use crate::worktree::{self, WorktreeError};
use std::path::Path;

/// Comando que se lanza en el pane nuevo.
///
/// Aislado aqui porque es un supuesto sobre el entorno del usuario: si Claude
/// Code se invoca de otra forma (un wrapper, otro nombre), esto es la linea que
/// hay que cambiar.
const CLAUDE_CMD: &str = "claude";

/// Cuanto esperamos a que la sesion arranque antes de escribirle el contexto.
///
/// MEDIDO: `send-keys` inmediatamente despues del `split-window` llega mientras
/// el shell todavia esta arrancando Claude, y el texto se pierde o acaba en el
/// shell en vez de en el prompt. No hay forma de preguntarle a tmux "ya esta
/// listo": el pane existe desde el primer instante. Es una espera fija y por eso
/// esta aqui arriba, marcada.
const CLAUDE_WARMUP: std::time::Duration = std::time::Duration::from_millis(2500);

/// Estados que valen como "en desarrollo", en orden de preferencia.
///
/// SUPUESTO FRAGIL, aislado aqui a proposito: el nombre del estado lo configura
/// cada proyecto y no hay ninguno garantizado. MEDIDO contra los proyectos
/// reales: ni RM ni VT tienen un estado llamado "In Dev"; los dos usan
/// "In Progress". Cablear un solo nombre haria que el arranque fallase siempre
/// en todos los proyectos existentes.
///
/// Son los mismos nombres que `jira_board::IN_PROGRESS_STATES` reparte en la
/// columna IN PROGRESS, y esa coincidencia es necesaria: mover la story a un
/// estado que el tablero pinta en otra columna dejaria la tarjeta donde estaba a
/// ojos del usuario, que leeria el arranque como que no funciono.
const DEV_STATES: &[&str] = &["In Dev", "In Development", "In Progress"];

/// Lo que el arranque hizo, para poder contarlo.
#[derive(Debug, Clone)]
pub struct Started {
    pub assignment: Assignment,
    /// El worktree ya existia: se retoma una story empezada.
    pub reused_worktree: bool,
    /// El pane ya existia: la story ya estaba arrancada.
    pub reused_pane: bool,
    /// Estado al que se movio la tarjeta, o `None` si ya estaba en uno de
    /// desarrollo y no se llamo a Jira.
    ///
    /// La distincion importa: una autotransicion SI escribe en el changelog, y
    /// veinte entradas iguales ensucian la tarjeta para cualquiera que la lea
    /// despues.
    pub moved_to: Option<String>,
}

/// Un fallo del arranque, con lo que quedo hecho.
///
/// Cada variante lleva el estado en el que quedo el sistema porque un "failed" a
/// secas no le sirve al usuario: necesita saber si tiene un worktree colgado o
/// una tarjeta movida. Es la diferencia entre poder arreglarlo y tener que ir a
/// mirar a mano.
#[derive(Debug)]
pub enum StartError {
    /// Fallo el worktree. No se creo nada, no hay nada que deshacer.
    Worktree(WorktreeError),
    /// Fallo abrir el pane. El worktree se ha eliminado y Jira no se ha tocado.
    PaneRolledBack {
        worktree_path: String,
        branch: String,
    },
    /// Fallo abrir el pane sobre un worktree que YA EXISTIA. No se deshace nada:
    /// es trabajo previo del usuario y borrarlo por un fallo del pane seria
    /// destruir lo que no habiamos creado. Jira sigue sin tocarse.
    PaneKeptExisting {
        worktree_path: String,
        branch: String,
    },
    /// Fallo abrir el pane Y ademas no se pudo eliminar el worktree. Jira sigue
    /// sin tocarse. Se distingue del anterior porque aqui queda algo en disco
    /// que el usuario tiene que quitar el mismo.
    PaneAndCleanup {
        worktree_path: String,
        branch: String,
        cleanup: WorktreeError,
    },
    /// Fallo la transicion. El worktree y el pane SIGUEN EN PIE: el trabajo
    /// local es valido y no se destruye por un fallo de red.
    Transition {
        worktree_path: String,
        branch: String,
        pane_id: String,
        source: JiraError,
    },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Worktree(e) => write!(f, "nothing was created: {}", e),
            StartError::PaneRolledBack {
                worktree_path,
                branch,
            } => write!(
                f,
                "could not open the tmux pane. The worktree {} and the branch {} were removed and Jira was not touched, so nothing is left behind. Check that tmux can split this window and try again.",
                worktree_path, branch
            ),
            StartError::PaneKeptExisting {
                worktree_path,
                branch,
            } => write!(
                f,
                "could not open the tmux pane. The worktree {} ({}) already existed and was kept as it was, and Jira was not touched. Check that tmux can split this window and try again.",
                worktree_path, branch
            ),
            StartError::PaneAndCleanup {
                worktree_path,
                branch,
                cleanup,
            } => write!(
                f,
                "could not open the tmux pane, and the worktree {} could NOT be removed: {}. Jira was not touched. Remove it yourself with: git worktree remove --force {} && git branch -D {}",
                worktree_path, cleanup, worktree_path, branch
            ),
            StartError::Transition {
                worktree_path,
                branch,
                pane_id,
                source,
            } => write!(
                f,
                "the worktree {} ({}) and the pane {} are ready and were kept, but the Jira card was NOT moved: {}. Move it in Jira yourself, or press s again once Jira answers.",
                worktree_path, branch, pane_id, source
            ),
        }
    }
}

/// Lo que hay que saber de una story para arrancarla. Se pasa junta para que la
/// firma no sea una fila de `&str` que se puedan intercambiar sin que el
/// compilador diga nada.
pub struct StoryRef<'a> {
    pub key: &'a str,
    pub summary: &'a str,
    /// El estado en el que la tarjeta esta AHORA, tal y como lo trajo la carga.
    /// Se compara antes de mover: el dato ya lo tenemos, y evitar la
    /// autotransicion no cuesta ninguna peticion.
    pub status: &'a str,
    pub project_key: &'a str,
}

/// Arranca una story: worktree, pane y transicion, en ese orden.
///
/// `existing` es la asignacion que ya hubiera para esa story. Con ella, arrancar
/// dos veces la misma story reutiliza el pane en vez de abrir otro.
pub fn start(
    client: &JiraClient,
    repo: &Path,
    story: &StoryRef,
    existing: Option<&Assignment>,
) -> Result<Started, StartError> {
    // 1. Worktree. Lo primero porque es lo mas facil de deshacer.
    let wt = worktree::ensure_for_key(repo, story.key).map_err(StartError::Worktree)?;
    let path_str = wt.path.to_string_lossy().into_owned();

    // 2. Pane. Si la story ya tenia uno vivo, se reutiliza: arrancar dos veces
    // no puede dejar dos sesiones sobre el mismo worktree pisandose.
    let (pane_id, reused_pane) = match existing.filter(|a| tmux::pane_exists(&a.pane_id)) {
        Some(a) => (a.pane_id.clone(), true),
        None => match open_pane(&path_str, story, &wt.branch) {
            Some(id) => (id, false),
            None => return Err(undo_worktree(repo, &wt, &path_str)),
        },
    };

    let assignment = Assignment {
        story_key: story.key.to_string(),
        pane_id: pane_id.clone(),
        worktree_path: path_str.clone(),
        branch: wt.branch.clone(),
        project_key: story.project_key.to_string(),
    };

    // 3. Transicion. La ultima porque es la unica que no se deshace sin dejar
    // rastro. Y solo si hace falta: si ya esta en un estado de desarrollo, no se
    // llama, porque la autotransicion escribe igualmente en el changelog.
    if is_dev_state(story.status) {
        return Ok(Started {
            assignment,
            reused_worktree: wt.reused,
            reused_pane,
            moved_to: None,
        });
    }

    match move_to_dev(client, story.key) {
        Ok(to) => Ok(Started {
            assignment,
            reused_worktree: wt.reused,
            reused_pane,
            moved_to: Some(to),
        }),
        // Lo local se queda. Ver la tabla del encabezado del modulo.
        Err(e) => Err(StartError::Transition {
            worktree_path: path_str,
            branch: wt.branch,
            pane_id,
            source: e,
        }),
    }
}

/// Abre el pane y le cuenta en que story esta.
///
/// Lo que se envia es DESCRIPTIVO: la clave, el summary y el worktree. No se
/// lanza ningun bucle autonomo (`/manager` y similares): el arranque abre la
/// sesion, y quien decide cuando empieza el trabajo de verdad es el usuario.
fn open_pane(cwd: &str, story: &StoryRef, branch: &str) -> Option<String> {
    let id = tmux::split_pane(cwd, CLAUDE_CMD)?;
    std::thread::sleep(CLAUDE_WARMUP);
    tmux::send_line(&id, &context_msg(story, cwd, branch));
    Some(id)
}

/// El texto que recibe la sesion recien abierta.
///
/// UNA SOLA LINEA, y esta MEDIDO: con el salto de linea dentro, `send-keys -l`
/// lo entrega tal cual y el prompt de Claude junta las dos partes sin separacion
/// ("...audioWorktree: /home/..."), que es justo el dato que la frase existe
/// para dar. El separador es " · " porque sobrevive a cualquier campo de texto.
pub fn context_msg(story: &StoryRef, worktree_path: &str, branch: &str) -> String {
    format!(
        "Working on {}: {} · Worktree: {} (branch {})",
        story.key, story.summary, worktree_path, branch
    )
}

/// Deshace el worktree tras un fallo del pane, y devuelve el error que
/// corresponde segun se pudiera deshacer o no.
///
/// Un worktree que NO habiamos creado (reutilizado) no se borra: seria destruir
/// trabajo previo del usuario por un fallo que no tiene nada que ver con el.
fn undo_worktree(repo: &Path, wt: &worktree::Worktree, path_str: &str) -> StartError {
    if wt.reused {
        return StartError::PaneKeptExisting {
            worktree_path: path_str.to_string(),
            branch: wt.branch.clone(),
        };
    }
    match worktree::remove(repo, wt) {
        Ok(()) => StartError::PaneRolledBack {
            worktree_path: path_str.to_string(),
            branch: wt.branch.clone(),
        },
        Err(cleanup) => StartError::PaneAndCleanup {
            worktree_path: path_str.to_string(),
            branch: wt.branch.clone(),
            cleanup,
        },
    }
}

/// Mueve la story al primer estado de desarrollo que su workflow acepte.
///
/// Se prueban en orden en vez de cablear uno: el nombre lo configura cada
/// proyecto (ver `DEV_STATES`). El error que se propaga es el del PRIMER intento
/// y no el del ultimo: es el que nombra el estado preferido y lista los destinos
/// disponibles, que es lo que el usuario necesita para arreglarlo.
fn move_to_dev(client: &JiraClient, key: &str) -> Result<String, JiraError> {
    let mut first: Option<JiraError> = None;
    for target in DEV_STATES {
        match client.transition_to(key, target) {
            Ok(t) => return Ok(t.to),
            Err(e) => {
                // Solo se prueba el siguiente nombre cuando el motivo es que ESE
                // estado no esta disponible. Un fallo de red o de credenciales
                // se propaga tal cual: reintentar con otro nombre repetiria una
                // ESCRITURA que puede haberse aplicado ya.
                if !matches!(e, JiraError::TransitionUnavailable { .. }) {
                    return Err(e);
                }
                if first.is_none() {
                    first = Some(e);
                }
            }
        }
    }
    Err(first.unwrap_or(JiraError::TransitionUnavailable {
        key: key.to_string(),
        target: DEV_STATES.first().copied().unwrap_or("In Dev").to_string(),
        available: Vec::new(),
    }))
}

/// Como se nombra el destino antes de arrancar, para que la confirmacion diga a
/// donde va la tarjeta.
///
/// Se nombran TODOS los candidatos y no solo el preferido: cual se aplica
/// depende del workflow del proyecto, y prometer "In Dev" a un proyecto que solo
/// tiene "In Progress" (que es el caso MEDIDO de RM y VT) seria ensenar en la
/// confirmacion un estado al que la tarjeta no va a ir. La confirmacion existe
/// justo para que lo que se acepta sea lo que ocurre.
pub fn dev_state_label() -> String {
    DEV_STATES.join(" / ")
}

/// Si un nombre de estado ya es de desarrollo. Compara con el mismo plegado que
/// usa el resto de la aplicacion, para que `IN PROGRESS` y `in  progress` sean
/// el mismo estado.
pub fn is_dev_state(status: &str) -> bool {
    let s = crate::jira::normalize_status(status);
    DEV_STATES
        .iter()
        .any(|d| crate::jira::normalize_status(d) == s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn story<'a>() -> StoryRef<'a> {
        StoryRef {
            key: "RM-9",
            summary: "Arreglar el reproductor de audio",
            status: "To Do",
            project_key: "RM",
        }
    }

    #[test]
    fn the_session_gets_the_key_the_summary_and_the_worktree() {
        let msg = context_msg(&story(), "/home/me/revolucionmusic.com-rm-9", "feat/rm-9");
        assert_eq!(
            msg,
            "Working on RM-9: Arreglar el reproductor de audio · \
             Worktree: /home/me/revolucionmusic.com-rm-9 (branch feat/rm-9)"
        );
        // Una sola linea: ver el doc de `context_msg`.
        assert_eq!(msg.lines().count(), 1);
    }

    #[test]
    fn the_session_is_never_told_to_start_working_on_its_own() {
        // La decision que este test protege: T09 abre la sesion, no lanza un
        // bucle autonomo. Un `/manager` colado aqui desarrollaria la story
        // entera sin supervision.
        let msg = context_msg(&story(), "/tmp/x", "feat/rm-9");
        assert!(!msg.contains("/manager"), "{}", msg);
        // Ninguna LINEA empieza por un comando slash, que es como se lanzaria un
        // bucle. Buscar "/" a secas no valdria: las rutas llevan barras.
        for l in msg.lines() {
            assert!(!l.trim_start().starts_with('/'), "{}", l);
        }
    }

    #[test]
    fn a_summary_with_accents_and_emoji_survives_intact() {
        let s = StoryRef {
            key: "VT-3",
            summary: "Añadir búsqueda 🔎 al índice",
            status: "To Do",
            project_key: "VT",
        };
        let msg = context_msg(&s, "/home/me/vortextual.com-vt-3", "feat/vt-3");
        assert!(msg.contains("Añadir búsqueda 🔎 al índice"));
    }

    #[test]
    fn the_states_that_count_as_development_are_recognised() {
        assert!(is_dev_state("In Progress"));
        assert!(is_dev_state("in progress"));
        assert!(is_dev_state("  IN   PROGRESS "));
        assert!(is_dev_state("In Dev"));
        assert!(is_dev_state("In Development"));
    }

    #[test]
    fn a_story_that_is_not_in_development_is_moved() {
        // Lo que decide si se llama o no a Jira. La autotransicion escribe en el
        // changelog, asi que "ya esta ahi" tiene que detectarse antes.
        assert!(!is_dev_state("To Do"));
        assert!(!is_dev_state("In Review"));
        assert!(!is_dev_state("Blocked"));
        assert!(!is_dev_state(""));
    }

    #[test]
    fn every_dev_state_lands_in_the_in_progress_column() {
        // La coincidencia con `jira_board` no es casual y no puede romperse: si
        // moviesemos la story a un estado que el tablero pinta en otra columna,
        // la tarjeta parecería no haberse movido.
        use crate::app::Col;
        use crate::jira::Story;
        for d in DEV_STATES {
            let s = Story {
                key: "RM-1".into(),
                summary: "x".into(),
                status: (*d).into(),
                status_category: "indeterminate".into(),
            };
            assert_eq!(
                crate::jira_board::column_for(&s),
                Some(Col::InProgress),
                "{} no cae en IN PROGRESS",
                d
            );
        }
    }

    #[test]
    fn a_failure_says_what_was_done_and_what_was_not() {
        // "Failed" a secas no sirve: el usuario necesita saber si le queda un
        // worktree colgado o una tarjeta movida.
        let e = StartError::PaneRolledBack {
            worktree_path: "/home/me/repo-rm-9".into(),
            branch: "feat/rm-9".into(),
        };
        let s = e.to_string();
        assert!(s.contains("were removed"));
        // La rama tambien: `git worktree remove` no la borra, y deshacer a
        // medias dejaria un feat/<slug> colgado que nadie pidio.
        assert!(s.contains("feat/rm-9"));
        assert!(s.contains("Jira was not touched"));

        // Un worktree que YA estaba no se destruye por un fallo del pane: es
        // trabajo previo del usuario, y el mensaje tiene que decir que se dejo.
        let e = StartError::PaneKeptExisting {
            worktree_path: "/home/me/repo-rm-9".into(),
            branch: "feat/rm-9".into(),
        };
        let s = e.to_string();
        assert!(s.contains("already existed and was kept"));
        assert!(s.contains("Jira was not touched"));

        let e = StartError::PaneAndCleanup {
            worktree_path: "/home/me/repo-rm-9".into(),
            branch: "feat/rm-9".into(),
            cleanup: WorktreeError::NotARepo {
                repo: "/home/me/repo".into(),
            },
        };
        let s = e.to_string();
        assert!(s.contains("could NOT be removed"));
        assert!(s.contains("Jira was not touched"));
        assert!(s.contains("git worktree remove --force /home/me/repo-rm-9"));

        let e = StartError::Transition {
            worktree_path: "/home/me/repo-rm-9".into(),
            branch: "feat/rm-9".into(),
            pane_id: "%42".into(),
            source: JiraError::Network {
                url: "https://x".into(),
                source: "timeout".into(),
            },
        };
        let s = e.to_string();
        assert!(s.contains("were kept"));
        assert!(s.contains("NOT moved"));
        assert!(s.contains("%42"));
    }
}

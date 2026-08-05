//! Agrupacion de las stories de Jira en el tablero.
//!
//! FRONTERA: logica pura. Aqui no se hace red (eso es `jira.rs`) ni se dibuja
//! (eso es `ui.rs`). Lo que entra son stories ya descargadas y lo que sale es
//! el reparto proyecto x columna que la vista pinta tal cual.
//!
//! DECISION: las columnas se agrupan por NOMBRE de estado con un mapa fijo, NO
//! por `statusCategory`. Parece al reves de lo obvio, y esta MEDIDO contra los
//! proyectos reales:
//!
//! ```text
//! === proyecto RM ===            === proyecto VT ===
//!   Done        -> done            Blocked     -> new
//!   In Progress -> indeterminate   Done        -> done
//!   In Review   -> indeterminate   In Progress -> indeterminate
//!   To Do       -> new             In Review   -> new
//!                                  To Do       -> new
//! ```
//!
//! En VT, `Blocked`, `In Review` y `To Do` comparten `statusCategory = new`:
//! agrupando por categoria caerian en la MISMA columna, justo los estados que
//! el tablero necesita distinguir. Y la categoria ni siquiera es consistente
//! entre proyectos: `In Review` es `indeterminate` en RM y `new` en VT.
//!
//! El unico uso de `statusCategory` es descartar lo terminal (ver `CAT_DONE`).

use crate::app::Col;
// `normalize_status` viene de `jira.rs` y no se duplica aqui: la resolucion de
// transiciones tiene que plegar los nombres de estado EXACTAMENTE igual que
// este reparto en columnas. Con dos copias acabarian divergiendo, y el sintoma
// seria una story que la vista coloca en una columna y la transicion no
// encuentra. Este modulo ya dependia de `jira.rs` por `Story`.
use crate::jira::{normalize_status, Story};

/// Categoria de estado terminal segun Jira. Es el UNICO uso que se le da a
/// `statusCategory`, y se usa aqui en vez del nombre "Done" porque ese nombre
/// es configurable por proyecto: un flujo puede llamarlo "Cerrado" o "Shipped"
/// y seguiria siendo terminal.
const CAT_DONE: &str = "done";

/// La categoria terminal, para quien MUEVE una tarjeta a un estado terminal sin
/// volver a preguntarle a la API.
///
/// Existe porque `column_for` decide con este campo y no con el nombre del estado,
/// asi que quien recoloca una story movida por ckan tiene que poder ponerle la
/// categoria correcta. Devolver LA CONSTANTE y no una copia es lo que hace que un
/// cambio aqui llegue a los dos sitios: un literal `"done"` escrito en `app.rs`
/// seria un literal copiado que no ata la constante. Ver `app::set_story_status`.
pub fn done_category() -> &'static str {
    CAT_DONE
}

/// SUPUESTO FRAGIL: los nombres de estado son texto libre que cada proyecto
/// configura a su gusto, asi que este mapa es una convencion, no una garantia.
/// Esta aislado aqui arriba para que anadir el estado de un flujo nuevo sea una
/// linea. La comparacion es case-insensitive y tolerante a espacios de sobra:
/// `in progress` y `In  Progress` son el mismo estado.
///
/// Lo que no aparezca aqui cae en `Col::Todo` (ver `column_for`).
const IN_PROGRESS_STATES: &[&str] = &["in progress", "in dev", "in development"];

/// Estados en los que el trabajo esta parado esperando a alguien. Recogen
/// `Blocked` e `In Review` a proposito: es la misma metafora que ya significa
/// WAITING en el ckan de tmux (la sesion espera al usuario), y conservarla vale
/// mas que inventar una columna nueva.
///
/// `impediment` y `on hold` estan aqui porque son los otros dos destinos a los
/// que `orchestrator::BLOCKED_STATES` puede mover una tarjeta bloqueada, y esa
/// coincidencia es OBLIGATORIA: sin ellos, una tarjeta movida a `Impediment`
/// caeria en TODO —el destino de lo desconocido— y el usuario veria su story
/// retroceder a la primera columna justo cuando la sesion dijo que necesita
/// algo. Un test lo blinda (`every_blocked_state_lands_in_the_waiting_column`).
///
/// `code review` esta por lo MISMO, aplicado a la publicacion: es uno de los
/// destinos de `orchestrator::REVIEW_STATES`, y sin el una tarjeta movida ahi al
/// abrir su Pull Request retrocederia hasta TODO. Otro test lo blinda
/// (`every_review_state_lands_in_the_waiting_column`).
const WAITING_STATES: &[&str] = &[
    "blocked",
    "impediment",
    "on hold",
    "in review",
    "review",
    "code review",
    "waiting",
];

/// Un proyecto de Jira con sus stories ya repartidas, o el motivo por el que no
/// se pudieron traer. Una swimlane del tablero.
#[derive(Debug, Clone)]
pub struct ProjectLane {
    /// Clave real del proyecto (`RM`), la que devuelve `resolve_project`.
    pub key: String,
    /// Nombre configurado por el usuario en el `[[mapping]]`. Se conserva
    /// porque es como el usuario llama al proyecto, y puede no ser la clave.
    pub name: String,
    /// Stories por columna, en el mismo orden que `Col`: Todo, InProgress,
    /// Waiting. Un `Vec` fijo de 3 y no un mapa: `Col` tiene tres variantes
    /// cableadas en el resto de la TUI y generalizarlo seria un rediseno.
    pub cols: [Vec<Story>; 3],
    /// Por que fallo la carga de este proyecto, si fallo. Un proyecto roto
    /// sigue pintando su swimlane con el error dentro: desaparecer seria peor,
    /// porque el usuario no sabria que le falta algo.
    pub error: Option<String>,
}

impl ProjectLane {
    /// Una swimlane con las stories ya agrupadas.
    pub fn new(key: String, name: String, stories: Vec<Story>) -> ProjectLane {
        let mut cols: [Vec<Story>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for s in stories {
            // El orden de llegada se conserva dentro de cada columna: es el que
            // impone el ORDER BY del JQL, y un orden estable evita que las
            // tarjetas bailen entre refrescos.
            if let Some(col) = column_for(&s) {
                cols[col.idx()].push(s);
            }
        }
        ProjectLane {
            key,
            name,
            cols,
            error: None,
        }
    }

    /// Una swimlane que no se pudo cargar. Se pinta igual, vacia y con el
    /// motivo, para que el fallo de un proyecto no borre a los demas.
    pub fn failed(key: String, name: String, error: String) -> ProjectLane {
        ProjectLane {
            key,
            name,
            cols: [Vec::new(), Vec::new(), Vec::new()],
            error: Some(error),
        }
    }

    pub fn stories_in(&self, col: Col) -> &[Story] {
        &self.cols[col.idx()]
    }

    /// Etiqueta de la swimlane. Muestra la clave real y, si el usuario mapeo el
    /// proyecto por nombre, tambien el nombre: son las dos formas por las que
    /// lo conoce y ninguna de las dos sobra.
    pub fn label(&self) -> String {
        if self.name.eq_ignore_ascii_case(&self.key) {
            self.key.clone()
        } else {
            format!("{} · {}", self.key, self.name)
        }
    }
}

/// El tablero completo: una swimlane por proyecto configurado.
#[derive(Debug, Clone, Default)]
pub struct JiraBoard {
    pub lanes: Vec<ProjectLane>,
}

impl JiraBoard {
    /// Stories de una swimlane y columna. Devuelve vacio si la posicion no
    /// existe, para que la navegacion no tenga que comprobar limites.
    pub fn stories(&self, lane_pos: usize, col: Col) -> &[Story] {
        match self.lanes.get(lane_pos) {
            Some(l) => l.stories_in(col),
            None => &[],
        }
    }
}

/// En que columna cae una story, o `None` si no se muestra.
///
/// Un estado desconocido cae en `Col::Todo` en vez de descartarse: una story
/// invisible es peor que una mal colocada, porque el usuario no puede ni saber
/// que existe para corregirla.
pub fn column_for(s: &Story) -> Option<Col> {
    // Lo terminal no se muestra. El tablero es de trabajo vivo; arrastrar el
    // historico completo lo llenaria de ruido.
    if s.status_category.trim().eq_ignore_ascii_case(CAT_DONE) {
        return None;
    }
    let name = normalize_status(&s.status);
    if IN_PROGRESS_STATES.contains(&name.as_str()) {
        return Some(Col::InProgress);
    }
    if WAITING_STATES.contains(&name.as_str()) {
        return Some(Col::Waiting);
    }
    Some(Col::Todo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn story(key: &str, status: &str, category: &str) -> Story {
        Story {
            key: key.into(),
            summary: format!("summary of {}", key),
            status: status.into(),
            status_category: category.into(),
            attachments: Vec::new(),
            description: String::new(),
            description_truncated: false,
            comments: Vec::new(),
        }
    }

    #[test]
    fn the_three_columns_get_their_states() {
        assert_eq!(column_for(&story("A-1", "To Do", "new")), Some(Col::Todo));
        assert_eq!(
            column_for(&story("A-2", "In Progress", "indeterminate")),
            Some(Col::InProgress)
        );
        assert_eq!(
            column_for(&story("A-3", "Blocked", "new")),
            Some(Col::Waiting)
        );
    }

    #[test]
    fn in_review_does_not_fall_in_todo() {
        // El bug que este mapa existe para evitar. En VT, `In Review` tiene
        // categoria `new` igual que `To Do`: agrupando por categoria acabaria en
        // TODO, que es justo la distincion que el tablero necesita.
        assert_eq!(
            column_for(&story("VT-1", "In Review", "new")),
            Some(Col::Waiting)
        );
        assert_eq!(
            column_for(&story("RM-1", "In Review", "indeterminate")),
            Some(Col::Waiting)
        );
    }

    #[test]
    fn the_same_state_lands_in_the_same_column_across_projects() {
        // La categoria de `In Review` cambia entre RM y VT; la columna no.
        let rm = column_for(&story("RM-1", "In Review", "indeterminate"));
        let vt = column_for(&story("VT-1", "In Review", "new"));
        assert_eq!(rm, vt);
    }

    #[test]
    fn done_is_not_shown() {
        assert_eq!(column_for(&story("A-4", "Done", "done")), None);
        // El nombre del estado terminal es configurable: manda la categoria.
        assert_eq!(column_for(&story("A-5", "Shipped", "done")), None);
        assert_eq!(column_for(&story("A-6", "Cerrado", "DONE")), None);
    }

    #[test]
    fn an_unknown_state_falls_in_todo_and_is_never_dropped() {
        assert_eq!(
            column_for(&story("A-7", "Pending triage", "new")),
            Some(Col::Todo)
        );
        assert_eq!(column_for(&story("A-8", "(unknown)", "")), Some(Col::Todo));
        // Sin categoria y con nombre raro tampoco desaparece.
        assert_eq!(column_for(&story("A-9", "Ñandú", "")), Some(Col::Todo));
    }

    #[test]
    fn state_names_compare_ignoring_case_and_spacing() {
        assert_eq!(
            column_for(&story("A-10", "in progress", "")),
            Some(Col::InProgress)
        );
        assert_eq!(
            column_for(&story("A-11", "  IN   PROGRESS  ", "")),
            Some(Col::InProgress)
        );
        assert_eq!(
            column_for(&story("A-12", "in development", "")),
            Some(Col::InProgress)
        );
        assert_eq!(column_for(&story("A-13", "WAITING", "")), Some(Col::Waiting));
    }

    #[test]
    fn a_lane_splits_a_mixed_bag_into_the_right_columns() {
        let lane = ProjectLane::new(
            "VT".into(),
            "vortextual.com".into(),
            vec![
                story("VT-1", "To Do", "new"),
                story("VT-2", "In Progress", "indeterminate"),
                story("VT-3", "In Review", "new"),
                story("VT-4", "Blocked", "new"),
                story("VT-5", "Done", "done"),
                story("VT-6", "Backlog", "new"),
            ],
        );
        let keys = |col: Col| -> Vec<String> {
            lane.stories_in(col).iter().map(|s| s.key.clone()).collect()
        };
        assert_eq!(keys(Col::Todo), vec!["VT-1", "VT-6"]);
        assert_eq!(keys(Col::InProgress), vec!["VT-2"]);
        assert_eq!(keys(Col::Waiting), vec!["VT-3", "VT-4"]);
    }

    #[test]
    fn the_order_inside_a_column_is_the_order_of_arrival() {
        // Estable entre refrescos: el JQL ya viene ordenado y no lo tocamos.
        let lane = ProjectLane::new(
            "RM".into(),
            "RM".into(),
            vec![
                story("RM-9", "To Do", "new"),
                story("RM-3", "To Do", "new"),
                story("RM-5", "To Do", "new"),
            ],
        );
        let keys: Vec<String> = lane
            .stories_in(Col::Todo)
            .iter()
            .map(|s| s.key.clone())
            .collect();
        assert_eq!(keys, vec!["RM-9", "RM-3", "RM-5"]);
    }

    #[test]
    fn a_project_without_stories_keeps_its_lane() {
        let lane = ProjectLane::new("RM".into(), "revolucionmusic".into(), Vec::new());
        assert!(lane.stories_in(Col::Todo).is_empty());
        assert!(lane.stories_in(Col::InProgress).is_empty());
        assert!(lane.stories_in(Col::Waiting).is_empty());
        assert!(lane.error.is_none());
        assert_eq!(lane.label(), "RM · revolucionmusic");
    }

    #[test]
    fn a_project_where_only_done_stories_live_shows_an_empty_lane() {
        let lane = ProjectLane::new(
            "RM".into(),
            "RM".into(),
            vec![story("RM-1", "Done", "done"), story("RM-2", "Done", "done")],
        );
        assert_eq!(lane.stories_in(Col::Todo).len(), 0);
        assert_eq!(lane.label(), "RM");
    }

    #[test]
    fn a_failed_project_keeps_its_lane_and_its_reason() {
        let lane = ProjectLane::failed("VT".into(), "vortextual.com".into(), "boom".into());
        assert_eq!(lane.error.as_deref(), Some("boom"));
        assert!(lane.stories_in(Col::Todo).is_empty());
    }

    #[test]
    fn one_failed_project_does_not_hide_the_others() {
        let board = JiraBoard {
            lanes: vec![
                ProjectLane::new("RM".into(), "RM".into(), vec![story("RM-1", "To Do", "new")]),
                ProjectLane::failed("VT".into(), "VT".into(), "boom".into()),
            ],
        };
        assert_eq!(board.lanes.len(), 2);
        assert_eq!(board.stories(0, Col::Todo).len(), 1);
        assert_eq!(board.stories(1, Col::Todo).len(), 0);
    }

    #[test]
    fn asking_for_a_lane_that_is_not_there_is_empty_not_a_panic() {
        let board = JiraBoard::default();
        assert!(board.stories(7, Col::Waiting).is_empty());
    }
}

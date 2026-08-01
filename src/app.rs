//! Estado en memoria del tablero y la logica de navegacion.

use crate::jira::JiraClient;
use crate::jira_board::JiraBoard;
use crate::orchestrator::{self, StoryRef};
use crate::store::{now, Assignments, Note, Prompt, Store};
use crate::tmux::{self, Pane, State};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Col {
    Todo = 0,
    InProgress = 1,
    Waiting = 2,
}

/// Posicion visual de una tarjeta dentro de la seccion activa, usada por la
/// navegacion 2D (←→ entre sub-columnas, ↑↓ dentro de una sub-columna).
#[derive(Debug, Clone, Copy)]
struct Cell {
    /// Indice lineal en column_cells (lo que guarda `App::row`).
    row: usize,
    /// Posicion de la lane en el orden de pintado.
    lane_pos: usize,
    /// Sub-columna: 0 = izquierda, 1 = derecha.
    subcol: usize,
    /// Fila dentro de la sub-columna de esa lane.
    vrow: usize,
}

impl Col {
    pub fn idx(self) -> usize {
        self as usize
    }
    pub fn from_idx(i: usize) -> Col {
        match i {
            0 => Col::Todo,
            1 => Col::InProgress,
            _ => Col::Waiting,
        }
    }
}

/// De donde salen las tarjetas del tablero.
///
/// Es un enum y no un flag suelto ni un `Option<Vec<Story>>` a proposito: el
/// compilador obliga a cubrir los dos casos en cada `match`, asi que anadir una
/// fuente no puede olvidarse en un rincon de la navegacion o del dibujado.
///
/// Las lanes de `Tmux` son las 9 lanes manuales del store; las de `Jira` son
/// los proyectos configurados. En los dos casos, lo que la navegacion maneja es
/// la POSICION de la lane en el orden de pintado.
pub enum Source {
    /// El tablero de siempre: prompts en TODO y panes de Claude por estado.
    Tmux,
    /// Una swimlane por proyecto de Jira. Navegar y recargar no escriben nada;
    /// la unica accion que toca algo es el arranque de una story (`s`), que es
    /// explicita y pide confirmacion.
    Jira(Jira),
}

/// Todo lo que la vista de Jira necesita para funcionar.
///
/// El cliente y los repos van AQUI y no sueltos en `App` porque solo tienen
/// sentido con esta fuente: en el tablero de tmux no hay ni proyectos ni
/// credenciales, y tenerlos como `Option` en `App` obligaria a comprobarlos en
/// cada uso en vez de que el `match` sobre `Source` lo garantice.
pub struct Jira {
    pub board: JiraBoard,
    /// Cliente ya autenticado. Lo construye `main.rs`, que es quien lee la
    /// configuracion; `app.rs` no lee disco ni monta credenciales.
    pub client: JiraClient,
    /// Clave REAL de proyecto (`RM`) -> repo del `[[mapping]]`. La clave real es
    /// la que llevan las swimlanes; la del fichero puede ser un nombre
    /// (`revolucionmusic`), asi que indexar por ella no encontraria nada.
    /// Sin esto no se sabe donde crear el worktree de una story.
    pub repos: HashMap<String, PathBuf>,
    /// Los `[[mapping]]` tal cual se leyeron. Los guarda para poder recargar sin
    /// volver a leer el disco: la configuracion se lee UNA vez, al arrancar.
    pub mappings: Vec<crate::config::Mapping>,
    /// Que pane atiende a que story. Ver `store::Assignments`.
    pub assignments: Assignments,
}

/// Que sesion hay detras de una story.
///
/// Son TRES casos y no dos porque existir y tener marca en el titulo son
/// preguntas distintas, y esa confusion es exactamente lo que hacia que una
/// story con sesion viva se pintara como huerfana. Es un enum para que el
/// dibujado tenga que cubrir el caso de en medio en vez de poder tratarlo como
/// "no hay pane".
pub enum StoryPane<'a> {
    /// Existe y su titulo lleva la marca de Claude, asi que ademas sabemos que
    /// esta haciendo (`⏳ working` / `✳ waiting for you`).
    Marked(&'a Pane),
    /// Existe —su id esta entre los panes vivos— pero aun no ha pintado marca.
    /// Es lo normal durante los primeros segundos de una sesion, mientras el
    /// dialogo de confianza tiene el titulo heredado del shell. Se sabe QUE HAY
    /// sesion, no que esta haciendo.
    ///
    /// No lleva el `pane_id`: de este pane no hay nada que ensenar. Su `loc` y
    /// su estado salen de `list_claude_panes`, que es la lista en la que aun no
    /// esta, y el id crudo no le sirve al usuario para llegar a el.
    Silent,
    /// No hay pane. En un estado de desarrollo, la tarjeta esta huerfana.
    None,
}

/// En que esta el usuario ahora mismo.
pub enum Mode {
    Board,
    /// Editor a pantalla completa de un prompt. `Some(i)` = editando el
    /// prompt i; `None` = prompt nuevo.
    PromptEdit {
        idx: Option<usize>,
        buf: String,
        cur: usize,
    },
    /// Editor de nota de un pane, dos campos.
    NoteEdit {
        pane: String,
        doing: String,
        next: String,
        /// 0 = doing, 1 = next
        field: usize,
    },
    /// Renombrar una lane.
    LaneRename {
        lane: usize,
        buf: String,
    },
    /// Confirmacion antes de escribir en un pane vivo. Deliberadamente
    /// explicita: send-keys sobre la sesion equivocada mete texto donde no toca.
    SendConfirm {
        prompt_idx: usize,
        targets: Vec<(String, String)>, // (pane_id, etiqueta)
        sel: usize,
    },
    /// Confirmacion antes de arrancar una story. Lleva los datos ya resueltos y
    /// no la posicion de la tarjeta: lo que el usuario acepta tiene que ser
    /// EXACTAMENTE lo que se va a ejecutar, y un refresco entre la pregunta y la
    /// respuesta puede mover la seleccion a otra story.
    StartConfirm(Start),
    Help,
}

/// El arranque que espera confirmacion.
pub struct Start {
    pub story_key: String,
    pub summary: String,
    /// Estado actual de la tarjeta. Decide si hay que llamar a Jira o no.
    pub status: String,
    pub project_key: String,
    pub repo: PathBuf,
    pub worktree_path: PathBuf,
    /// La rama en la que se va a trabajar de verdad. En un worktree que ya
    /// existe es la SUYA, que puede no ser `feat/<slug>`.
    pub branch: String,
    /// La rama que le tocaria por su slug. Solo para poder avisar cuando la real
    /// no es esa: es lo que el usuario querra saber ANTES de aceptar, porque
    /// significa que esta retomando un worktree que no esta donde esperaba.
    pub nominal_branch: String,
    /// Estado destino, para poder ensenarlo antes de aceptar.
    pub target: String,
    /// Los adjuntos de la story, tal y como los trajo la ultima carga.
    ///
    /// Se copian aqui junto al resto por el mismo motivo que el estado: lo que
    /// el usuario acepta tiene que ser EXACTAMENTE lo que se ejecuta, y una
    /// recarga entre la pregunta y la respuesta cambiaria la lista bajo los pies.
    ///
    /// De aqui sale tambien el recuento que ensena la confirmacion, SIN ninguna
    /// peticion nueva al pulsar `s`: el dato ya vino en el `fields` de
    /// `list_stories`. La contrapartida aceptada es que puede estar viejo si
    /// alguien adjunto algo tras el ultimo refresco; `r` lo actualiza.
    pub attachments: Vec<crate::jira::Attachment>,
    /// La descripcion de la story, YA APLANADA a texto plano por `jira.rs`.
    ///
    /// Se copia aqui por el mismo motivo que los adjuntos: lo que el usuario
    /// acepta tiene que ser EXACTAMENTE lo que se escribe, y una recarga entre
    /// la pregunta y la respuesta la cambiaria bajo los pies. De aqui sale
    /// tambien el recuento de lineas de la confirmacion, SIN ninguna peticion
    /// nueva al pulsar `s`: vino en el mismo `fields` que el resto.
    pub description: String,
    /// Si esa descripcion venia recortada por pasar del tope.
    pub description_truncated: bool,
}

pub struct App {
    /// De donde salen las tarjetas. Ver `Source`.
    pub source: Source,
    pub store: Store,
    pub panes: Vec<Pane>,
    /// Ids de TODOS los panes vivos, tengan marca de Claude en el titulo o no.
    ///
    /// Va aparte de `panes` porque responde a otra pregunta. `panes` sale de
    /// `list_claude_panes`, que filtra por la marca del titulo y por tanto dice
    /// QUE ESTA HACIENDO una sesion; esta lista sale de `list_pane_ids` y dice
    /// si el pane EXISTE. Confundirlas es justo el fallo que documenta el
    /// doc-comment de `tmux::list_pane_ids`: un pane recien creado, parado en el
    /// dialogo de confianza, conserva el titulo del shell mas de 20 segundos.
    live_panes: Vec<String>,
    /// Si tmux contesto en el ultimo refresco.
    ///
    /// Se guarda porque `persist` PODA el board (notas, lanes, continuous,
    /// blocked) contra los panes de `self.panes`, y esa lista se queda vacia
    /// cuando el comando falla. Sin esta bandera, guardar cualquier cambio
    /// mientras tmux no responde borraria del disco las notas de todos los
    /// panes. Mismo criterio que la poda del registro: si no se sabe que vive,
    /// no se tira nada.
    tmux_answered: bool,
    /// pane_id -> epoch en que entro en su estado actual.
    pub since: HashMap<String, u64>,
    /// pane_id -> estado en el ultimo refresco, para detectar transiciones.
    prev_state: HashMap<String, State>,
    /// Modo continuous: pane_id -> "armado" para reenviar. Se arma al activar
    /// el modo y cada vez que la sesion vuelve a trabajar; se desarma al enviar
    /// "continua". Asi no repetimos el envio mientras sigue parada por lo mismo:
    /// solo tras un nuevo ciclo de trabajo.
    cont_armed: HashMap<String, bool>,
    pub col: Col,
    pub row: usize,
    pub mode: Mode,
    pub status: String,
    pub should_quit: bool,
    /// Sub-columnas por seccion en el ultimo pintado (1 o 2). Lo fija el
    /// dibujado segun el ancho de pantalla; la navegacion ←→ lo consulta para
    /// moverse entre sub-columnas antes de saltar de seccion.
    pub section_cols: usize,
    /// Hay una recarga de Jira pedida y sin servir.
    ///
    /// La peticion se separa de la ejecucion a proposito: la llamada a la API
    /// bloquea el bucle de eventos varios segundos, y `main.rs` la sirve DESPUES
    /// de pintar el aviso, para que el usuario vea que se esta cargando en vez
    /// de una interfaz congelada sin explicacion. Ademas el HTTP se queda en
    /// `main.rs`, que es de donde no puede salir.
    pub jira_reload_pending: bool,
    /// Hay un arranque aceptado y sin ejecutar.
    ///
    /// Mismo motivo que `jira_reload_pending`: el arranque bloquea el bucle unos
    /// segundos por la red (bajar los adjuntos y mover la tarjeta son dos idas a
    /// Jira) y por git (crear el worktree), y `main.rs` lo sirve DESPUES de
    /// pintar el aviso, para que el usuario vea "starting RM-9…" en vez de una
    /// interfaz congelada sin explicacion.
    pub start_pending: Option<Start>,
}

impl App {
    pub fn new() -> App {
        let mut a = App::empty(Source::Tmux);
        a.refresh();
        a
    }

    /// El tablero de Jira. La carga de stories NO se hace aqui: viene ya hecha
    /// desde `main.rs`, que es quien lee la configuracion y habla con la red.
    pub fn new_jira(jira: Jira) -> App {
        let mut a = App::empty(Source::Jira(jira));
        // Refrescamos igual: en modo Jira la marca de estado del pane que va
        // dentro de cada tarjeta sale de tmux, asi que la lista de panes hace
        // falta tambien aqui.
        a.refresh();
        a
    }

    fn empty(source: Source) -> App {
        App {
            source,
            store: Store::load(),
            panes: Vec::new(),
            live_panes: Vec::new(),
            // Hasta que un refresco diga lo contrario no hemos hablado con
            // tmux, asi que no hay derecho a podar nada.
            tmux_answered: false,
            since: HashMap::new(),
            prev_state: HashMap::new(),
            cont_armed: HashMap::new(),
            col: Col::Todo,
            row: 0,
            mode: Mode::Board,
            status: "ready".into(),
            should_quit: false,
            section_cols: 1,
            jira_reload_pending: false,
            start_pending: None,
        }
    }

    /// Pide una recarga del tablero de Jira. No la ejecuta: la sirve `main.rs`,
    /// que es el unico que puede llamar a la API.
    pub fn request_jira_reload(&mut self) {
        self.jira_reload_pending = true;
        self.status = "loading from Jira…".into();
    }

    /// Sustituye las stories por las recien cargadas, conservando la posicion
    /// del cursor en lo posible. Lo llama `main.rs` tras releer la API.
    ///
    /// Solo cambia el tablero y el mapeo a repos: el cliente y las asignaciones
    /// siguen siendo los mismos, y rehacerlos aqui perderia el registro de que
    /// pane atiende a que story.
    ///
    /// Los repos se rehacen porque un proyecto que fallo al resolverse en el
    /// arranque no dejo entrada, y al recargar puede resolverse ya.
    pub fn set_jira_board(&mut self, board: JiraBoard, repos: HashMap<String, PathBuf>) {
        if let Source::Jira(j) = &mut self.source {
            j.board = board;
            j.repos = repos;
        }
        self.clamp();
    }

    /// Si el tablero no admite las acciones del tablero de tmux (prompts, notas,
    /// lanes, envios). En modo Jira no las admite: sus tarjetas son stories, no
    /// prompts ni panes, y el indice de la seleccion apunta a otra lista.
    ///
    /// Lo unico que el modo Jira SI hace es arrancar una story, que tiene su
    /// propio camino (`start_selected`) y su confirmacion.
    pub fn is_read_only(&self) -> bool {
        matches!(self.source, Source::Jira(_))
    }

    /// Relee tmux y actualiza los contadores de tiempo por estado.
    ///
    /// Los tiempos no se pueden recuperar hacia atras: tmux no guarda desde
    /// cuando un pane tiene ese titulo. Los contamos desde que arranca el
    /// proceso, asi que al abrir el tablero todo empieza en 0.
    pub fn refresh(&mut self) {
        // Se pregunta por existencia una sola vez y se reparte: la usan la poda
        // del registro y `pane_for_story`. Dos llamadas darian ademas dos fotos
        // distintas de tmux en el mismo refresco.
        //
        // `None` es "tmux no contesto", NO "no hay panes" (ver
        // `tmux::list_pane_ids`). Se pasa sin convertir a `apply_refresh`, que
        // es quien decide que hacer con la ignorancia.
        let panes = tmux::list_claude_panes();
        let live = tmux::list_pane_ids();
        self.apply_refresh(panes, live);
    }

    /// La parte de `refresh` que no habla con tmux: recibe ya las dos respuestas
    /// y decide con ellas.
    ///
    /// Va aparte para poder EJERCITARLA con un tmux que no contesta. Con la
    /// llamada dentro, la unica forma de probar la poda seria construir el
    /// estado a mano, que prueba el dibujado y no el camino que lo produce.
    fn apply_refresh(&mut self, panes: Vec<Pane>, live: Option<Vec<String>>) {
        self.panes = panes;
        let t = now();
        let mut seen = Vec::new();

        for p in &self.panes {
            seen.push(p.id.clone());
            match self.prev_state.get(&p.id) {
                Some(&old) if old == p.state => {}
                _ => {
                    self.since.insert(p.id.clone(), t);
                }
            }
            self.prev_state.insert(p.id.clone(), p.state);
        }

        self.since.retain(|k, _| seen.contains(k));
        self.prev_state.retain(|k, _| seen.contains(k));
        self.cont_armed.retain(|k, _| seen.contains(k));

        // El modo continuous escribe en panes vivos. En la vista de Jira no se
        // conduce: el usuario abrio un tablero para MIRAR sus stories y no
        // espera que eso teclee en sus sesiones.
        match &mut self.source {
            Source::Tmux => self.drive_continuous(),
            // Un pane cerrado a mano deja su asignacion huerfana. Se descarta
            // aqui tambien, y no solo al cargar, porque el pane puede morir
            // durante la sesion y la tarjeta seguiria diciendo que hay trabajo
            // en marcha cuando ya no lo hay.
            //
            // Se poda contra TODOS los panes vivos y NO contra `seen`, que solo
            // lleva los que `list_claude_panes` reconoce por la marca del titulo.
            // La diferencia no es teorica: un pane recien creado tarda en pintar
            // la marca, asi que el primer refresco tras arrancar una story
            // borraria su asignacion: la story volveria a "sin pane" y un
            // segundo arranque abriria otro pane sobre el mismo worktree.
            //
            // Y si tmux no contesto (`None`) NO SE PODA NADA. Ese vector vacio
            // que devolvia antes al fallar borraba el registro entero del disco,
            // permanentemente y sin decir nada. No saber que panes viven no es
            // saber que no vive ninguno: se deja el registro tal cual y el
            // siguiente refresco, con tmux respondiendo, lo poda de verdad.
            Source::Jira(j) => {
                if let Some(live) = &live {
                    if j.assignments.prune(live) {
                        j.assignments.save();
                    }
                }
            }
        }
        // Misma regla para la lista en memoria: sin respuesta de tmux se
        // conserva la anterior. Vaciarla pintaria como huerfanas todas las
        // stories con sesion viva y la pista de la tarjeta invitaria a pulsar
        // `s`, que abre el segundo pane que este arreglo evita.
        self.tmux_answered = live.is_some();
        if let Some(live) = live {
            self.live_panes = live;
        }
        self.clamp();
    }

    /// Mensaje que el modo continuous escribe cuando la sesion se para. Ademas
    /// de pedir que siga, le da las dos formas de cerrar el modo: termine, o no
    /// puedo seguir sin ti. Cada una se senaliza escribiendo un fichero, que
    /// ckan lee en el siguiente refresco y usa para apagar el modo.
    ///
    /// Damos las dos salidas a proposito. Con solo la de "termine", una sesion
    /// que necesita algo del humano no tiene forma de decirlo: se queda
    /// recibiendo "continua" en bucle, porque responder al mensaje la devuelve
    /// a Working y la rearma.
    ///
    /// Le decimos ademas que no invente trabajo. Sin esa frase, una sesion que
    /// ya termino interpreta el "continua" repetido como que quieres mas cosas
    /// y se pone a cambiar ficheros que nadie le pidio: hacer de mas es peor
    /// que pararse.
    fn continue_msg(pane_id: &str) -> String {
        format!(
            "continua. Cuando hayas terminado del todo y no quede nada por hacer, \
             ejecuta en una shell: {done}  (asi me avisas; no lo hagas hasta acabar \
             de verdad). Si no puedes seguir porque necesitas algo de mi (una \
             credencial, una decision, un comando interactivo), ejecuta en su lugar: \
             {blocked}  y dime en el chat que te falta. Este mensaje es automatico: \
             lo escribe ckan cuando tu sesion se para, no lo tecleo yo. Si el trabajo \
             ya esta hecho, senaliza y para — no te inventes tareas nuevas ni toques \
             nada que no te hayan pedido.",
            done = tmux::signal_cmd(pane_id, tmux::Signal::Done),
            blocked = tmux::signal_cmd(pane_id, tmux::Signal::Blocked),
        )
    }

    /// Motor del modo continuous. En cada refresco:
    /// - Si la sesion dejo una senal (termine / necesito algo), apagamos el
    ///   modo y consumimos la senal.
    /// - Si la sesion esta parada (Waiting) y armada, le reenviamos "continua"
    ///   con Enter y la desarmamos hasta que vuelva a trabajar.
    fn drive_continuous(&mut self) {
        // Trabajamos sobre una copia de la lista: mutamos el store dentro.
        let ids: Vec<String> = self.store.continuous.clone();
        let mut dirty = false;
        for id in ids {
            let Some(p) = self.panes.iter().find(|p| p.id == id) else {
                continue;
            };
            // Senal que haya dejado la sesion. La consumimos siempre al leerla,
            // para que no vuelva a cerrar el modo la proxima vez que lo actives.
            if let Some(sig) = tmux::read_signal(&id) {
                tmux::clear_signal(&id);
                self.store.clear_continuous(&id);
                self.cont_armed.remove(&id);
                match sig {
                    tmux::Signal::Done => {
                        self.status = format!("continuous off · {} finished", p.loc);
                    }
                    tmux::Signal::Blocked => {
                        // Necesita algo de ti. Apagamos el modo igual que con
                        // Done (seguir mandando "continua" no desbloquea nada)
                        // y lo anotamos para que la tarjeta lo siga avisando.
                        self.store.set_blocked(&id);
                        self.status = format!("continuous off · {} needs you", p.loc);
                    }
                }
                dirty = true;
                continue;
            }
            match p.state {
                State::Working => {
                    // Sigue trabajando: la rearmamos para el siguiente paron.
                    self.cont_armed.insert(id.clone(), true);
                }
                State::Waiting => {
                    let armed = self.cont_armed.get(&id).copied().unwrap_or(true);
                    if armed {
                        tmux::send_line(&id, &Self::continue_msg(&id));
                        self.cont_armed.insert(id.clone(), false);
                        self.status = format!("continuous · nudged {}", p.loc);
                    }
                }
            }
        }
        if dirty {
            self.persist();
        }
    }

    /// Ids de los panes CON MARCA de Claude en el titulo, que es de donde sale
    /// `self.panes`.
    ///
    /// No es lo mismo que `live_panes`, y el nombre lo dice ahora: aquella lista
    /// responde a "existe" (sale de `tmux::list_pane_ids`) y esta a "se le ve la
    /// marca". Se llamaba `live_ids()`, un nombre a un caracter de distancia de
    /// la otra, justo para las dos preguntas que costo separar. Aqui la marca es
    /// lo que se quiere: el board de tmux se construye sobre ella, y sus notas y
    /// lanes se archivan por el pane que las ensena.
    pub fn marked_ids(&self) -> Vec<String> {
        self.panes.iter().map(|p| p.id.clone()).collect()
    }

    /// La sesion que esta atendiendo una story.
    ///
    /// PRIMERO el registro de asignaciones, que es un dato CIERTO: lo escribio
    /// la propia aplicacion en el momento de crear el pane, con el `pane_id` que
    /// tmux le devolvio. Y con el registro delante, EXISTIR se decide por id
    /// contra los panes vivos, no por la marca del titulo: la marca responde a
    /// "que esta haciendo" y no a "existe" (ver `tmux::list_pane_ids`), asi que
    /// un pane recien creado —o parado en el dialogo de confianza, que MEDIDO
    /// mantiene el titulo del shell mas de 20 segundos— existe aunque no este en
    /// `self.panes`. Darlo por muerto hacia que la tarjeta pidiera pulsar `s`
    /// sobre una story con sesion viva, y obedecer esa pista abre un segundo
    /// pane sobre el mismo worktree.
    ///
    /// La heuristica por nombre queda como FALLBACK y no se borra: sigue siendo
    /// la unica pista para un pane que el usuario haya abierto por su cuenta. Es
    /// un SUPUESTO FRAGIL — un titulo que Claude reescribe o una ventana
    /// renombrada bastan para que falle, y no casa `RM-9-hotfix` con `RM-9`
    /// porque el guion no es separador — y por eso se consulta la SEGUNDA. Ahi
    /// SI hace falta la marca: sin registro, un pane anonimo no se puede atar a
    /// ninguna story.
    ///
    /// La clave se busca como palabra completa: sin eso, `RM-1` casaria dentro
    /// de `RM-12` y la tarjeta equivocada se marcaria como atendida.
    pub fn pane_for_story(&self, key: &str) -> StoryPane<'_> {
        if let Source::Jira(j) = &self.source {
            if let Some(a) = j.assignments.for_story(key) {
                // Una asignacion no cae al fallback en ningun caso: el registro
                // es la respuesta buena, y buscar por nombre despues solo podria
                // devolver un pane que NO es el de esa story.
                if let Some(p) = self.panes.iter().find(|p| p.id == a.pane_id) {
                    return StoryPane::Marked(p);
                }
                if self.live_panes.contains(&a.pane_id) {
                    return StoryPane::Silent;
                }
                // Ni marca ni existencia: el pane murio de verdad. Este es el
                // caso huerfano legitimo, el que tiene que ver la pista de `s`.
                return StoryPane::None;
            }
        }
        match self
            .panes
            .iter()
            .find(|p| mentions_key(&p.window, key) || mentions_key(&p.title, key))
        {
            Some(p) => StoryPane::Marked(p),
            None => StoryPane::None,
        }
    }

    pub fn elapsed(&self, pane_id: &str) -> Option<u64> {
        self.since.get(pane_id).map(|&s| now().saturating_sub(s))
    }

    /// Indices de los prompts que caen en una lane.
    pub fn prompts_in(&self, lane: usize) -> Vec<usize> {
        (0..self.store.prompts.len())
            .filter(|&i| self.store.prompts[i].lane == lane)
            .collect()
    }

    /// Panes de una lane y columna, ordenados por tiempo descendente: lo que
    /// lleva mas rato parado sube arriba.
    pub fn panes_in(&self, lane: usize, col: Col) -> Vec<usize> {
        let want = match col {
            Col::InProgress => State::Working,
            Col::Waiting => State::Waiting,
            Col::Todo => return Vec::new(),
        };
        let mut v: Vec<usize> = (0..self.panes.len())
            .filter(|&i| {
                self.panes[i].state == want && self.store.lane_of(&self.panes[i].id) == lane
            })
            .collect();
        v.sort_by_key(|&i| std::cmp::Reverse(self.elapsed(&self.panes[i].id).unwrap_or(0)));
        v
    }

    /// Lanes en el orden en que se pintan.
    ///
    /// El valor identifica la lane para el resto del codigo: en `Tmux` es el
    /// indice de lane del store (que NO coincide con su posicion, porque las
    /// lanes se reordenan sin cambiar de indice); en `Jira` es la posicion del
    /// proyecto, que ahi si son lo mismo.
    pub fn lanes(&self) -> Vec<usize> {
        match &self.source {
            Source::Tmux => self.store.lane_order.clone(),
            Source::Jira(j) => (0..j.board.lanes.len()).collect(),
        }
    }

    /// Cuantas tarjetas tiene una lane en una columna. Es lo unico que la
    /// navegacion necesita saber de una seccion: que hay dentro es cosa del
    /// dibujado.
    pub fn cards_in(&self, lane: usize, col: Col) -> usize {
        match &self.source {
            Source::Tmux => {
                if col == Col::Todo {
                    self.prompts_in(lane).len()
                } else {
                    self.panes_in(lane, col).len()
                }
            }
            Source::Jira(j) => j.board.stories(lane, col).len(),
        }
    }

    /// Todas las celdas de la columna activa, aplanadas lane por lane.
    /// Devuelve (lane, indice de la tarjeta dentro de esa lane y columna).
    pub fn column_cells(&self, col: Col) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        // En el orden de pintado, para que ↑↓ siga lo que se ve en pantalla.
        for lane in self.lanes() {
            match &self.source {
                // En tmux el indice apunta a `store.prompts` / `self.panes`, que
                // no es el orden de pintado: hay que resolverlo.
                Source::Tmux => {
                    let items = if col == Col::Todo {
                        self.prompts_in(lane)
                    } else {
                        self.panes_in(lane, col)
                    };
                    for i in items {
                        out.push((lane, i));
                    }
                }
                // En Jira las stories ya vienen agrupadas por lane y columna,
                // asi que el indice es la posicion dentro de esa seccion.
                Source::Jira(j) => {
                    for i in 0..j.board.stories(lane, col).len() {
                        out.push((lane, i));
                    }
                }
            }
        }
        out
    }

    fn clamp(&mut self) {
        let n = self.column_cells(self.col).len();
        if n == 0 {
            self.row = 0;
        } else if self.row >= n {
            self.row = n - 1;
        }
    }

    pub fn selected(&self) -> Option<(usize, usize)> {
        self.column_cells(self.col).get(self.row).copied()
    }

    /// Geometria visual de la seccion activa: una celda por tarjeta con su
    /// indice lineal (`row` en column_cells) y su posicion en pantalla
    /// (lane en orden de pintado, sub-columna 0/1, y fila dentro de la
    /// sub-columna). Reproduce el reparto del dibujado: dentro de cada lane la
    /// primera mitad de las tarjetas (ceil) va a la sub-columna izquierda y el
    /// resto a la derecha, cuando hay dos sub-columnas.
    fn grid(&self) -> Vec<Cell> {
        let ncol = self.section_cols.max(1);
        let mut out = Vec::new();
        let mut row = 0usize; // indice lineal, en el mismo orden que column_cells
        for (lane_pos, lane) in self.lanes().into_iter().enumerate() {
            let n = self.cards_in(lane, self.col);
            // Corte izquierda/derecha, igual que el dibujado.
            let split = if ncol >= 2 { n.div_ceil(2) } else { n };
            for k in 0..n {
                let (subcol, vrow) = if k < split {
                    (0usize, k)
                } else {
                    (1usize, k - split)
                };
                out.push(Cell {
                    row,
                    lane_pos,
                    subcol,
                    vrow,
                });
                row += 1;
            }
        }
        out
    }

    pub fn move_col(&mut self, d: i32) {
        // Primero intentamos movernos entre sub-columnas de la misma seccion;
        // solo si ya estamos en el borde saltamos a la seccion contigua.
        let grid = self.grid();
        if let Some(cur) = grid.iter().find(|c| c.row == self.row).copied() {
            let target_sub = cur.subcol as i32 + d;
            if target_sub >= 0 {
                // Buscamos en la MISMA lane la sub-columna destino, a la fila
                // visual mas cercana. Si existe, nos quedamos en esta seccion.
                let candidates: Vec<&Cell> = grid
                    .iter()
                    .filter(|c| c.lane_pos == cur.lane_pos && c.subcol as i32 == target_sub)
                    .collect();
                if let Some(best) = candidates
                    .iter()
                    .min_by_key(|c| (c.vrow as i32 - cur.vrow as i32).abs())
                {
                    self.row = best.row;
                    return;
                }
            }
        }
        // Borde de la seccion: cambiamos de columna (TODO/IN PROGRESS/WAITING).
        let i = self.col.idx() as i32 + d;
        let new = Col::from_idx(i.clamp(0, 2) as usize);
        if new != self.col {
            self.col = new;
            self.row = 0;
        }
    }

    pub fn move_row(&mut self, d: i32) {
        // ↑↓ se mueve dentro de la sub-columna actual. Con una sola sub-columna
        // esto es el recorrido lineal de siempre.
        let grid = self.grid();
        if grid.is_empty() {
            return;
        }
        let Some(cur) = grid.iter().find(|c| c.row == self.row).copied() else {
            return;
        };
        // Celdas de la misma sub-columna (atravesando lanes), en orden de
        // pintado. Nos movemos por esa lista con envoltura.
        let column: Vec<&Cell> = grid.iter().filter(|c| c.subcol == cur.subcol).collect();
        if let Some(pos) = column.iter().position(|c| c.row == self.row) {
            let np = ((pos as i32 + d).rem_euclid(column.len() as i32)) as usize;
            self.row = column[np].row;
        } else if d != 0 {
            self.row = ((self.row as i32 + d).rem_euclid(grid.len() as i32)) as usize;
        }
    }

    /// Corta en seco una accion del tablero de tmux cuando la fuente es Jira, y
    /// lo dice. Devuelve `true` si hay que abortar.
    ///
    /// `main.rs` ya no ata esas teclas en modo Jira, asi que esto es la segunda
    /// linea. Vale la pena: el indice de la seleccion apunta a las stories de la
    /// lane, no a `self.panes`, asi que una accion que se colase indexaria una
    /// lista que no es la suya. Un mensaje es mejor que un panico.
    fn deny_if_read_only(&mut self) -> bool {
        if self.is_read_only() {
            self.status = "not available on the Jira board — [s] starts a story, [r] reloads, [q] quits".into();
            return true;
        }
        false
    }

    /// Manda la tarjeta seleccionada a la lane que ocupa esa POSICION.
    /// La tecla 1 siempre lleva a la lane de arriba, la 2 a la siguiente, etc.,
    /// independientemente de como se hayan reordenado.
    pub fn assign_lane(&mut self, pos: usize) {
        if self.deny_if_read_only() {
            return;
        }
        let lane = self.store.lane_at_position(pos);
        let Some((_, i)) = self.selected() else { return };
        match self.col {
            Col::Todo => {
                if let Some(p) = self.store.prompts.get_mut(i) {
                    p.lane = lane;
                }
            }
            _ => {
                let id = self.panes[i].id.clone();
                self.store.pane_lane.insert(id, lane);
            }
        }
        let label = self.store.lane_label(lane);
        self.status = format!("→ {}", label);
        self.persist();
        self.clamp();
    }

    /// Mueve la lane de la seleccion una posicion arriba/abajo, con todo su
    /// contenido (nombre, prompts, panes). No cambia el indice de la lane, asi
    /// que las teclas 1-9 siguen llevando a la misma lane de siempre.
    pub fn move_lane(&mut self, down: bool) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((lane, item)) = self.selected() else {
            self.status = "nothing selected".into();
            return;
        };
        if !self.store.swap_lane(lane, down) {
            self.status = if down {
                "already the last swimlane".into()
            } else {
                "already the first swimlane".into()
            };
            return;
        }

        // La selecion debe seguir a la tarjeta, no quedarse en la misma fila:
        // tras mover la lane, esa fila muestra contenido de otra lane.
        if let Some(row) = self
            .column_cells(self.col)
            .iter()
            .position(|&(l, i)| l == lane && i == item)
        {
            self.row = row;
        }

        let label = self.store.lane_label(lane);
        self.status = format!("{} → position {}", label, self.store.position_of(lane) + 1);
        self.persist();
    }

    pub fn persist(&mut self) {
        // La vista de Jira no escribe el board: sus stories son estado remoto y
        // no se persisten. Guardar aqui solo podria podar entradas de panes que
        // ahora mismo no existen, que es un efecto que quien solo queria MIRAR
        // sus stories no ha pedido.
        if self.is_read_only() {
            return;
        }
        // Sin respuesta de tmux, `self.panes` esta vacio porque el comando
        // fallo, no porque no haya sesiones: podar con eso borraria las notas de
        // todos los panes. Se guarda igual — el cambio que el usuario acaba de
        // hacer tiene que llegar al disco — pero sin tirar nada.
        if !self.tmux_answered {
            self.store.save_without_pruning();
            return;
        }
        let ids = self.marked_ids();
        self.store.save(&ids);
    }

    // ---- acciones ----

    pub fn start_new_prompt(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        self.mode = Mode::PromptEdit {
            idx: None,
            buf: String::new(),
            cur: 0,
        };
    }

    pub fn start_edit(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((_, i)) = self.selected() else { return };
        match self.col {
            Col::Todo => {
                let buf = self.store.prompts[i].text.clone();
                let cur = buf.len();
                self.mode = Mode::PromptEdit {
                    idx: Some(i),
                    buf,
                    cur,
                };
            }
            _ => {
                let id = self.panes[i].id.clone();
                let n = self.store.notes.get(&id).cloned().unwrap_or_default();
                self.mode = Mode::NoteEdit {
                    pane: id,
                    doing: n.doing,
                    next: n.next,
                    field: 0,
                };
            }
        }
    }

    pub fn commit_prompt(&mut self, idx: Option<usize>, buf: String) {
        let text = buf.trim_end().to_string();
        if text.trim().is_empty() {
            // Un prompt vacio no aporta nada: si estabas editando, lo borramos.
            if let Some(i) = idx {
                self.store.prompts.remove(i);
                self.status = "prompt deleted".into();
            }
        } else {
            match idx {
                Some(i) => self.store.prompts[i].text = text,
                None => {
                    let lane = self.selected().map(|(l, _)| l).unwrap_or(0);
                    self.store.prompts.push(Prompt { text, lane });
                    self.status = "prompt saved".into();
                }
            }
        }
        self.mode = Mode::Board;
        self.persist();
        self.clamp();
    }

    pub fn commit_note(&mut self, pane: String, doing: String, next: String) {
        if doing.trim().is_empty() && next.trim().is_empty() {
            self.store.notes.remove(&pane);
        } else {
            self.store.notes.insert(
                pane,
                Note {
                    doing: doing.trim().into(),
                    next: next.trim().into(),
                    touched: now(),
                },
            );
        }
        self.mode = Mode::Board;
        self.status = "note saved".into();
        self.persist();
    }

    pub fn delete_selected(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((_, i)) = self.selected() else { return };
        if self.col == Col::Todo {
            self.store.prompts.remove(i);
            self.status = "prompt deleted".into();
            self.persist();
            self.clamp();
        } else {
            self.status = "only TODO prompts can be deleted".into();
        }
    }

    pub fn copy_selected(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((_, i)) = self.selected() else { return };
        if self.col == Col::Todo {
            tmux::copy(&self.store.prompts[i].text);
            self.status = "copied (OSC52 + tmux buffer: prefix+])".into();
        } else {
            self.status = "nothing to copy here".into();
        }
    }

    /// Prepara el envio: lista de panes destino para que elijas y confirmes.
    pub fn start_send(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((_, i)) = self.selected() else { return };
        if self.col != Col::Todo {
            self.status = "only TODO prompts can be sent".into();
            return;
        }
        if self.panes.is_empty() {
            self.status = "no Claude panes to send to".into();
            return;
        }
        // Primero los panes de la misma lane que el prompt: son los candidatos
        // probables, y asi el destino correcto queda bajo el cursor de salida.
        let lane = self.store.prompts[i].lane;
        let mut ordered: Vec<&crate::tmux::Pane> = self.panes.iter().collect();
        ordered.sort_by_key(|p| {
            let same = self.store.lane_of(&p.id) != lane;
            // Dentro de cada grupo, los que te esperan antes que los ocupados.
            let busy = p.state == State::Working;
            (same, busy)
        });

        let targets: Vec<(String, String)> = ordered
            .iter()
            .map(|p| {
                let st = if p.state == State::Working {
                    "working"
                } else {
                    "waiting for you"
                };
                let mark = if self.store.lane_of(&p.id) == lane {
                    "▸ "
                } else {
                    "  "
                };
                (
                    p.id.clone(),
                    format!("{}{}  {}  {} · {}", mark, p.loc, p.window, p.title, st),
                )
            })
            .collect();
        self.mode = Mode::SendConfirm {
            prompt_idx: i,
            targets,
            sel: 0,
        };
    }

    /// Escribe el prompt en el pane. NO manda Enter: lo revisas y lo lanzas tu.
    pub fn do_send(&mut self, prompt_idx: usize, pane_id: String) {
        let text = self.store.prompts[prompt_idx].text.clone();
        tmux::send_text(&pane_id, &text);

        // El prompt pasa a ser la nota "haciendo" del pane: asi la tarjeta
        // completa su viaje de TODO a la columna de estado.
        let mut n = self.store.notes.get(&pane_id).cloned().unwrap_or_default();
        let first: String = text.lines().next().unwrap_or("").chars().take(80).collect();
        n.doing = first;
        n.touched = now();
        self.store.notes.insert(pane_id.clone(), n);
        self.store.prompts.remove(prompt_idx);

        self.mode = Mode::Board;
        self.status = "typed into the pane — press Enter there to run it".into();
        // Persistimos ANTES de saltar: el foco se va a otro pane y no volvemos
        // a pasar por aqui.
        self.persist();
        self.clamp();

        // Saltamos al pane destino para que baste con pulsar Enter.
        tmux::focus_pane(&pane_id);
    }

    pub fn focus_selected(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((_, i)) = self.selected() else { return };
        if self.col == Col::Todo {
            self.status = "[s] sends the prompt to a pane".into();
        } else {
            tmux::focus_pane(&self.panes[i].id);
            self.status = format!("→ {}", self.panes[i].loc);
        }
    }

    /// Alterna el modo continuous de la sesion seleccionada. Solo aplica a
    /// panes de Claude (IN PROGRESS / WAITING), no a los prompts de TODO.
    pub fn toggle_continuous(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let Some((_, i)) = self.selected() else { return };
        if self.col == Col::Todo {
            self.status = "continuous mode applies to sessions, not TODO prompts".into();
            return;
        }
        let id = self.panes[i].id.clone();
        let loc = self.panes[i].loc.clone();
        let on = self.store.toggle_continuous(&id);
        if on {
            // Recien activado: armado para actuar en el proximo paron (o ya, si
            // esta parado, en el siguiente refresco). Reactivar es la forma de
            // decir "ya te he desbloqueado", asi que retiramos el aviso: si no,
            // la tarjeta se quedaria marcada para siempre. Y descartamos
            // cualquier senal vieja que quedase sin consumir, para que no
            // apague el modo nada mas encenderlo.
            self.store.clear_blocked(&id);
            tmux::clear_signal(&id);
            self.cont_armed.insert(id, true);
            self.status = format!("continuous ON · {} — I'll keep it going", loc);
        } else {
            self.cont_armed.remove(&id);
            self.status = format!("continuous off · {}", loc);
        }
        self.persist();
    }

    pub fn start_rename(&mut self) {
        if self.deny_if_read_only() {
            return;
        }
        let lane = self.selected().map(|(l, _)| l).unwrap_or(0);
        let buf = self.store.lane_names[lane].clone();
        self.mode = Mode::LaneRename { lane, buf };
    }

    pub fn commit_rename(&mut self, lane: usize, buf: String) {
        self.store.lane_names[lane] = buf.trim().to_string();
        self.mode = Mode::Board;
        self.status = "swimlane renamed".into();
        self.persist();
    }

    // ---- arranque de una story ----

    /// Prepara el arranque de la story seleccionada y pide confirmacion.
    ///
    /// AQUI NO SE CREA NADA. Todo lo que se hace es resolver los datos (repo,
    /// ruta del worktree, rama, destino) para poder ensenarlos: el usuario tiene
    /// que ver que se va a crear ANTES de aceptar, no despues.
    pub fn start_selected(&mut self) {
        let Source::Jira(j) = &self.source else {
            // La tecla no esta atada en el tablero de tmux, asi que esto es la
            // segunda linea; ahi `s` ya significa enviar un prompt.
            self.status = "starting a story needs the Jira board — run ckan --jira".into();
            return;
        };
        let Some((lane, i)) = self.selected() else {
            self.status = "no story selected".into();
            return;
        };
        let Some(story) = j.board.stories(lane, self.col).get(i) else {
            self.status = "no story selected".into();
            return;
        };
        let Some(project_key) = j.board.lanes.get(lane).map(|l| l.key.clone()) else {
            self.status = "no story selected".into();
            return;
        };
        // Sin repo no hay donde crear el worktree. El proyecto viene de un
        // `[[mapping]]`, asi que esto solo pasa si la clave real que resolvio
        // Jira no es la que se mapeo; se dice cual falta para poder arreglarlo.
        let Some(repo) = j.repos.get(&project_key).cloned() else {
            self.status = format!(
                "no repo mapped for {} — add a [[mapping]] block with its repo",
                project_key
            );
            return;
        };

        let slug = crate::worktree::slug_for_key(&story.key);
        if slug.is_empty() {
            self.status = format!("cannot build a branch name from {}", story.key);
            return;
        }
        // La ruta se calcula sobre el worktree PRINCIPAL, la misma fuente que usa
        // `ensure_for_key` al crearlo. Partir del repo del `[[mapping]]` tal cual
        // ensenaria otra ruta si ese repo fuera un worktree, y el usuario habria
        // aceptado algo distinto de lo que ocurre.
        let main = match crate::worktree::main_worktree(&repo) {
            Ok(p) => p,
            // Sin ruta no hay confirmacion que ensenar, y seguir con una
            // inventada seria peor: se dice ya, antes de que el usuario acepte
            // nada. El mensaje de `WorktreeError` ya apunta al `[[mapping]]`.
            Err(e) => {
                self.status = format!("{}: {}", story.key, e);
                return;
            }
        };
        let worktree_path = crate::worktree::path_for_slug(&main, &slug);
        let nominal_branch = crate::worktree::branch_for_slug(&slug);
        // La rama tambien sale de git y no del slug: si el worktree ya existe y
        // el usuario lo dejo en otra rama, ahi es donde va a arrancar Claude, y
        // ensenar la nominal seria prometer algo que no ocurre.
        let branch = crate::worktree::branch_preview(&repo, &worktree_path, &nominal_branch);
        self.mode = Mode::StartConfirm(Start {
            story_key: story.key.clone(),
            summary: story.summary.clone(),
            status: story.status.clone(),
            project_key,
            worktree_path,
            branch,
            nominal_branch,
            repo,
            target: orchestrator::dev_state_label(),
            attachments: story.attachments.clone(),
            description: story.description.clone(),
            description_truncated: story.description_truncated,
        });
    }

    /// Acepta el arranque, pero NO lo ejecuta: lo deja pedido y pone el aviso.
    ///
    /// La ejecucion la sirve `main.rs`, igual que la recarga de Jira y por el
    /// mismo motivo: arrancar bloquea el bucle unos segundos, y sin pintar antes
    /// el aviso la interfaz se queda muda y parece colgada justo cuando el
    /// usuario acaba de pulsar `y`.
    pub fn confirm_start(&mut self, s: Start) {
        self.mode = Mode::Board;
        self.status = format!("starting {}…", s.story_key);
        self.start_pending = Some(s);
    }

    /// Ejecuta el arranque ya confirmado.
    ///
    /// La secuencia entera vive en `orchestrator.rs`; aqui solo se le pasa lo
    /// que necesita y se traduce el resultado a estado de la aplicacion:
    /// registro en disco, tarjeta movida en el modelo en memoria, y mensaje.
    pub fn run_start(&mut self, s: Start) {
        let Source::Jira(j) = &mut self.source else {
            return;
        };
        let story = StoryRef {
            key: &s.story_key,
            summary: &s.summary,
            status: &s.status,
            project_key: &s.project_key,
            attachments: &s.attachments,
            description: &s.description,
            description_truncated: s.description_truncated,
        };
        let existing = j.assignments.for_story(&s.story_key).cloned();
        // El pane que acaba de nacer, para darlo por vivo sin esperar al
        // refresco. Se resuelve dentro del `match` y se aplica fuera, porque
        // `j` tiene prestado `self.source` mientras dura.
        let mut opened = None;
        match orchestrator::start(&j.client, &s.repo, &story, existing.as_ref()) {
            Ok(done) => {
                let pane_id = done.assignment.pane_id.clone();
                j.assignments.set(done.assignment.clone());
                j.assignments.save();
                // La tarjeta se mueve en el tablero SIN volver a la red: el
                // estado nuevo lo acabamos de escribir nosotros y lo conocemos.
                // La tecla `r` sigue siendo para los cambios hechos FUERA.
                if let Some(to) = &done.moved_to {
                    set_story_status(&mut j.board, &s.story_key, to);
                }
                self.status = start_summary(&s.story_key, &pane_id, &done);
                opened = Some(pane_id);
                self.clamp();
            }
            Err(e) => {
                // El mensaje de cada variante ya dice que quedo hecho y que no.
                self.status = format!("{}: {}", s.story_key, e);
            }
        }
        // El pane existe: lo acabamos de crear y tmux nos devolvio su id. Sin
        // esto la tarjeta se pinta huerfana durante el frame siguiente —hasta el
        // refresco de turno— y ese frame es JUSTO el que el usuario mira tras
        // aceptar. No hace falta preguntarle a tmux: es el mismo dato que nos
        // dio al crearlo, y `refresh` lo confirmara enseguida.
        if let Some(id) = opened {
            if !self.live_panes.contains(&id) {
                self.live_panes.push(id);
            }
        }
    }
}

/// Cambia el estado de una story ya cargada, para que el reparto en columnas la
/// recoloque en el siguiente frame.
///
/// Se mueve la story de columna a mano en vez de recalcular el tablero entero:
/// `ProjectLane::new` agrupa al construirse, asi que reordenar exige sacarla de
/// donde esta y volver a meterla.
fn set_story_status(board: &mut JiraBoard, key: &str, status: &str) {
    for lane in &mut board.lanes {
        for c in 0..lane.cols.len() {
            let Some(pos) = lane.cols[c].iter().position(|s| s.key == key) else {
                continue;
            };
            let mut story = lane.cols[c].remove(pos);
            story.status = status.to_string();
            // La categoria tambien: sin ella una story movida a un estado
            // terminal seguiria pintandose. El destino del arranque no lo es,
            // pero dejarla con la categoria vieja seria guardar un dato falso.
            story.status_category = "indeterminate".to_string();
            match crate::jira_board::column_for(&story) {
                Some(col) => lane.cols[col.idx()].push(story),
                // Un estado que el tablero no muestra: la tarjeta desaparece,
                // igual que si hubiera llegado asi de la API.
                None => {}
            }
            return;
        }
    }
}

/// Que contarle al usuario tras un arranque con exito.
///
/// Dice las cosas por separado — worktree, imagenes, pane y tarjeta — porque
/// cada una pudo hacerse o no, y "started" a secas no distingue haber creado un
/// worktree de haber retomado uno que ya estaba.
///
/// Los adjuntos entran aqui aunque el arranque haya ido bien: la descarga es la
/// unica parte que puede fallar SIN abortar, asi que este mensaje es el unico
/// sitio donde el usuario se entera de que una imagen no llego. Callarlo le
/// haria creer que la sesion vio una captura que nunca recibio.
fn start_summary(key: &str, pane_id: &str, done: &orchestrator::Started) -> String {
    let wt = if done.reused_worktree {
        "worktree reused"
    } else {
        "worktree created"
    };
    let pane = if done.reused_pane {
        "pane reused"
    } else {
        "pane opened"
    };
    let card = match &done.moved_to {
        Some(to) => format!("moved to {}", to),
        None => "already in progress, not moved".to_string(),
    };
    let mut msg = format!("{} started · {} · ", key, wt);
    // Una story SIN descripcion no anade nada, igual que una sin adjuntos: el
    // mensaje queda identico al de antes de que este paso existiera. Y cuando SI
    // la hay se cuenta en LINEAS, la misma unidad que enseno la confirmacion.
    if done.description.path.is_some() {
        msg.push_str(&format!(
            "description {}{} · ",
            orchestrator::lines(done.description.lines),
            if done.description.truncated {
                " (truncated)"
            } else {
                ""
            }
        ));
    }
    // Una story SIN adjuntos no anade nada: el mensaje tiene que quedar
    // identico al de antes de que este paso existiera.
    if !done.attachments.is_empty() {
        msg.push_str(&format!(
            "{} downloaded · ",
            orchestrator::images(done.attachments.saved.len())
        ));
    }
    msg.push_str(&format!("{} {} · {}", pane, pane_id, card));
    // Un fallo al escribir la descripcion NO aborta el arranque, asi que este es
    // el UNICO sitio donde el usuario se entera. Callarlo le haria creer que la
    // sesion leyo un texto que nunca recibio.
    if let Some(why) = &done.description.failed {
        msg.push_str(&format!(" · description not available to the session: {}", why));
    }
    if !done.attachments.skipped.is_empty() {
        // El motivo de cada descarte, no un recuento: "2 skipped" no le dice al
        // usuario si fue por tamano, por tipo o por un fallo de red, que son
        // tres arreglos distintos.
        msg.push_str(&format!(
            " · not downloaded: {}",
            done.attachments.skipped.join("; ")
        ));
    }
    msg
}

/// Si un texto menciona la clave de una story como palabra completa.
///
/// El corte por caracteres no alfanumericos es lo que impide que `RM-1` case
/// dentro de `RM-12`. Se compara sin distinguir mayusculas porque el usuario
/// escribe el nombre de la ventana a mano.
fn mentions_key(text: &str, key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    text.split(|c: char| !c.is_alphanumeric() && c != '-')
        .any(|w| w.eq_ignore_ascii_case(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_matches_as_a_whole_word() {
        assert!(mentions_key("RM-9 arreglar el player", "RM-9"));
        assert!(mentions_key("worktree/RM-9", "RM-9"));
        assert!(mentions_key("rm-9", "RM-9"));
        assert!(mentions_key("[RM-9]", "RM-9"));
    }

    #[test]
    fn a_key_does_not_match_a_longer_one() {
        // El fallo que la comparacion por palabra existe para evitar: marcar la
        // tarjeta equivocada como atendida.
        assert!(!mentions_key("RM-12 otra cosa", "RM-1"));
        assert!(!mentions_key("VT-100", "VT-10"));
    }

    #[test]
    fn an_empty_key_matches_nothing() {
        assert!(!mentions_key("cualquier cosa", ""));
        assert!(!mentions_key("", ""));
    }

    fn board_with(status: &str) -> JiraBoard {
        use crate::jira::Story;
        use crate::jira_board::ProjectLane;
        JiraBoard {
            lanes: vec![ProjectLane::new(
                "RM".into(),
                "revolucionmusic".into(),
                vec![
                    Story {
                        key: "RM-9".into(),
                        summary: "Arreglar el reproductor".into(),
                        status: status.into(),
                        status_category: "new".into(),
                        attachments: Vec::new(),
                        description: String::new(),
                        description_truncated: false,
                    },
                    Story {
                        key: "RM-12".into(),
                        summary: "Otra cosa".into(),
                        status: "To Do".into(),
                        status_category: "new".into(),
                        attachments: Vec::new(),
                        description: String::new(),
                        description_truncated: false,
                    },
                ],
            )],
        }
    }

    #[test]
    fn accepting_a_start_leaves_a_notice_on_screen_before_anything_blocks() {
        // El hallazgo A2: el arranque bloquea el bucle mientras habla con la red
        // (adjuntos y transicion) y con git, y sin aviso la interfaz parecia
        // colgada. `y` solo deja el arranque PEDIDO y pone el texto; ejecutar es
        // cosa de `main.rs`, que dibuja antes. Si esto volviera a ejecutar aqui,
        // el aviso no se veria nunca.
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("To Do"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        a.confirm_start(Start {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor".into(),
            status: "To Do".into(),
            project_key: "RM".into(),
            repo: PathBuf::from("/nope"),
            worktree_path: PathBuf::from("/nope-rm-9"),
            branch: "feat/rm-9".into(),
            nominal_branch: "feat/rm-9".into(),
            target: "In Progress".into(),
            attachments: Vec::new(),
            description: String::new(),
            description_truncated: false,
        });
        assert!(a.status.contains("RM-9"));
        assert!(a.status.contains("starting"));
        assert!(a.start_pending.is_some());
        assert!(matches!(a.mode, Mode::Board));
    }

    #[test]
    fn a_story_the_app_moved_changes_column_without_going_back_to_the_network() {
        // El criterio: la tarjeta se mueve en el tablero SIN pulsar `r`. Lo que
        // lo hace posible es que el estado nuevo lo acabamos de escribir
        // nosotros, asi que no hay nada que preguntar.
        let mut b = board_with("To Do");
        assert_eq!(b.stories(0, Col::Todo).len(), 2);
        assert_eq!(b.stories(0, Col::InProgress).len(), 0);

        set_story_status(&mut b, "RM-9", "In Progress");
        assert_eq!(b.stories(0, Col::InProgress).len(), 1);
        assert_eq!(b.stories(0, Col::InProgress)[0].key, "RM-9");
        assert_eq!(b.stories(0, Col::InProgress)[0].status, "In Progress");
        // La otra no se toca.
        assert_eq!(b.stories(0, Col::Todo).len(), 1);
        assert_eq!(b.stories(0, Col::Todo)[0].key, "RM-12");
    }

    /// Un arranque con exito, para ejercitar el resumen sin ejecutar nada.
    fn started(attachments: orchestrator::Attachments) -> orchestrator::Started {
        orchestrator::Started {
            assignment: crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%42".into(),
                worktree_path: "/home/me/repo-rm-9".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            },
            reused_worktree: false,
            reused_pane: false,
            attachments,
            // Sin descripcion por defecto: es el caso mas comun en Jira, y asi
            // los tests de T09d siguen midiendo exactamente lo que median.
            description: orchestrator::Description::default(),
            moved_to: Some("In Progress".into()),
        }
    }

    /// El mismo arranque, pero con descripcion. Aparte para que los tests de
    /// T09d no tengan que nombrar un campo que no les importa.
    fn started_with(description: orchestrator::Description) -> orchestrator::Started {
        orchestrator::Started {
            description,
            ..started(orchestrator::Attachments::default())
        }
    }

    #[test]
    fn the_start_message_says_how_many_lines_the_description_had() {
        // En LINEAS, la misma unidad que enseno la confirmacion antes de
        // aceptar: si el resumen contara en otra, el usuario no podria comprobar
        // que recibio lo que acepto.
        let done = started_with(orchestrator::Description {
            path: Some(".ckan/story.md".into()),
            lines: 12,
            truncated: false,
            failed: None,
        });
        let msg = start_summary("RM-9", "%42", &done);
        assert!(msg.contains("description 12 lines"), "{}", msg);
    }

    #[test]
    fn a_truncated_description_says_so_in_the_summary_too() {
        // Un aviso que miente es peor que ninguno: la sesion NO leyo la
        // descripcion entera y el usuario tiene que saberlo.
        let done = started_with(orchestrator::Description {
            path: Some(".ckan/story.md".into()),
            lines: 900,
            truncated: true,
            failed: None,
        });
        let msg = start_summary("RM-9", "%42", &done);
        assert!(msg.contains("description 900 lines (truncated)"), "{}", msg);
    }

    #[test]
    fn a_description_that_could_not_be_written_is_reported() {
        // Un fallo al escribirla NO aborta el arranque, asi que este mensaje es
        // el unico sitio donde el usuario se entera de que la sesion arranco sin
        // el texto. Callarlo le haria leer como despiste de Claude lo que fue un
        // fichero que no llego.
        let done = started_with(orchestrator::Description {
            path: None,
            lines: 12,
            truncated: false,
            failed: Some("could not write .ckan/story.md: No space left on device".into()),
        });
        let msg = start_summary("RM-9", "%42", &done);
        assert!(msg.contains("description not available"), "{}", msg);
        assert!(msg.contains("No space left on device"), "{}", msg);
        // Y NO puede anunciar lineas que la sesion no tiene: seria justo el
        // aviso que miente.
        assert!(!msg.contains("description 12 lines"), "{}", msg);
    }

    #[test]
    fn a_start_without_a_description_says_exactly_what_it_said_before() {
        // La regresion mas probable de T09e, y la sonda de control de los tres
        // tests de arriba: una story sin descripcion (el caso MAS COMUN en Jira)
        // no puede ganar ni una palabra en el resumen.
        let msg = start_summary("RM-9", "%42", &started(orchestrator::Attachments::default()));
        assert!(!msg.contains("description"), "{}", msg);
        assert_eq!(
            msg,
            "RM-9 started · worktree created · pane opened %42 · moved to In Progress"
        );
    }

    #[test]
    fn the_start_message_says_how_many_images_came_down() {
        // Uno de los tres criterios del click-path: el usuario tiene que poder
        // leer en el arranque cuantas imagenes recibio la sesion.
        let done = started(orchestrator::Attachments {
            saved: vec![
                ".ckan/attachments/a.png".into(),
                ".ckan/attachments/b.png".into(),
            ],
            skipped: Vec::new(),
        });
        let msg = start_summary("RM-9", "%42", &done);
        assert!(msg.contains("2 images downloaded"), "{}", msg);
        assert!(msg.contains("worktree created"), "{}", msg);
        assert!(msg.contains("moved to In Progress"), "{}", msg);
    }

    #[test]
    fn a_start_without_attachments_says_exactly_what_it_said_before() {
        // La regresion mas probable: una story sin adjuntos no puede ganar ni
        // una palabra en el resumen.
        let msg = start_summary("RM-9", "%42", &started(orchestrator::Attachments::default()));
        assert_eq!(
            msg,
            "RM-9 started · worktree created · pane opened %42 · moved to In Progress"
        );
    }

    #[test]
    fn what_was_not_downloaded_is_said_with_its_reason() {
        // Un descarte silencioso es peor que no descargar: el usuario creeria
        // que Claude vio una captura que nunca recibio. Y el MOTIVO importa
        // porque "2 skipped" no distingue tamano, tipo y fallo de red, que son
        // tres arreglos distintos.
        let done = started(orchestrator::Attachments {
            saved: vec![".ckan/attachments/a.png".into()],
            skipped: vec![
                "notas.pdf (not an image: application/pdf)".into(),
                "enorme.png (too big: 12.0 MB > 10.0 MB)".into(),
            ],
        });
        let msg = start_summary("RM-9", "%42", &done);
        assert!(msg.contains("1 image downloaded"), "{}", msg);
        assert!(msg.contains("not downloaded:"), "{}", msg);
        assert!(msg.contains("notas.pdf"), "{}", msg);
        assert!(msg.contains("not an image"), "{}", msg);
        assert!(msg.contains("enorme.png"), "{}", msg);
        assert!(msg.contains("too big"), "{}", msg);
    }

    #[test]
    fn a_failed_download_is_reported_even_though_the_start_succeeded() {
        // La descarga es la unica parte que puede fallar SIN abortar, asi que
        // este mensaje es el unico sitio donde el usuario se entera.
        let done = started(orchestrator::Attachments {
            saved: Vec::new(),
            skipped: vec!["shot.png (Jira answered 500 for https://x)".into()],
        });
        let msg = start_summary("RM-9", "%42", &done);
        assert!(msg.contains("0 images downloaded"), "{}", msg);
        assert!(msg.contains("shot.png"), "{}", msg);
        assert!(msg.contains("500"), "{}", msg);
    }

    #[test]
    fn moving_a_story_that_is_not_on_the_board_changes_nothing() {
        let mut b = board_with("To Do");
        set_story_status(&mut b, "VT-1", "In Progress");
        assert_eq!(b.stories(0, Col::Todo).len(), 2);
        assert_eq!(b.stories(0, Col::InProgress).len(), 0);
    }

    #[test]
    fn the_registry_answers_before_the_name_heuristic() {
        // Un pane cuyo titulo menciona OTRA story. Sin registro, la heuristica
        // lo daria por bueno; con registro, la respuesta es la del registro.
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("To Do"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        a.panes = vec![
            Pane {
                id: "%17".into(),
                loc: "0:1.0".into(),
                window: "RM-12".into(),
                title: "RM-12 otra cosa".into(),
                state: State::Working,
            },
            Pane {
                id: "%18".into(),
                loc: "0:1.1".into(),
                window: "shell".into(),
                title: "sin marca".into(),
                state: State::Waiting,
            },
        ];
        // Sin registro, la heuristica encuentra el pane por el nombre.
        assert_eq!(marked_id(&a, "RM-12"), Some("%17"));

        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-12".into(),
                pane_id: "%18".into(),
                worktree_path: "/x".into(),
                branch: "feat/rm-12".into(),
                project_key: "RM".into(),
            });
        }
        // Con registro manda el registro, aunque el titulo diga otra cosa.
        assert_eq!(marked_id(&a, "RM-12"), Some("%18"));
    }

    #[test]
    fn an_orphan_assignment_reads_as_no_pane_and_never_falls_back() {
        // Si el registro apunta a un pane muerto, la respuesta es "no hay pane".
        // Caer a la heuristica ahi solo podria devolver un pane que NO es suyo.
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("To Do"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        a.panes = vec![Pane {
            id: "%17".into(),
            loc: "0:1.0".into(),
            window: "RM-9".into(),
            title: "RM-9 el reproductor".into(),
            state: State::Working,
        }];
        // %17 vive; el %99 del registro no. Esto es lo que distingue el caso
        // huerfano de una sesion recien arrancada, y sin la lista poblada el
        // test pasaria por la razon equivocada.
        a.live_panes = vec!["%17".into()];
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%99".into(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::None));
    }

    #[test]
    fn a_registered_pane_that_has_not_painted_its_mark_still_counts_as_alive() {
        // EL FALLO de esta ronda. El pane recien creado conserva el titulo del
        // shell (`dev-vm`) mientras el dialogo de confianza esta abierto, asi
        // que `list_claude_panes` no lo devuelve. Decidir la existencia por esa
        // lista daba la story por huerfana y la tarjeta pedia pulsar `s` sobre
        // una sesion viva: obedecerla abre un segundo pane en el mismo worktree.
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        // Sin marca en el titulo: `list_claude_panes` lo filtro y `panes` esta
        // vacio. Pero el pane existe, y `list_pane_ids` si lo ve.
        a.panes = Vec::new();
        a.live_panes = vec!["%260".into()];
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%260".into(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::Silent));

        // Sonda de control: el mismo estado con el pane MUERTO tiene que dar
        // huerfano. Si no, la medida no distingue los dos casos.
        a.live_panes = Vec::new();
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::None));
    }

    #[test]
    fn a_registered_pane_with_a_mark_still_reports_its_state() {
        // La existencia se decide por id, pero el ESTADO que se ensena sigue
        // saliendo de la marca del titulo: para eso sirve. Un pane vivo Y con
        // marca no puede degradarse a `Silent`.
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        a.panes = vec![Pane {
            id: "%260".into(),
            loc: "0:1.2".into(),
            window: "ckan".into(),
            title: "waiting for you".into(),
            state: State::Waiting,
        }];
        a.live_panes = vec!["%260".into()];
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%260".into(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        match a.pane_for_story("RM-9") {
            StoryPane::Marked(p) => {
                assert_eq!(p.id, "%260");
                assert_eq!(p.state, State::Waiting);
                assert_eq!(p.loc, "0:1.2");
            }
            _ => panic!("un pane vivo y con marca tiene que llegar como Marked"),
        }
    }

    #[test]
    fn without_a_registry_a_live_but_unmarked_pane_belongs_to_no_story() {
        // El tablero de tmux y las stories sin asignacion siguen dependiendo de
        // la marca, y tienen que hacerlo: un pane anonimo no se puede atar a
        // ninguna story. La existencia por id solo vale con registro delante,
        // que es quien dice de quien es ese pane.
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        a.panes = Vec::new();
        a.live_panes = vec!["%260".into()];
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::None));
    }

    /// El id del pane cuando la story tiene uno con marca. Los tests comparan
    /// ids, no variantes, cuando lo que miden es CUAL de los panes contesta.
    fn marked_id<'a>(a: &'a App, key: &str) -> Option<&'a str> {
        match a.pane_for_story(key) {
            StoryPane::Marked(p) => Some(p.id.as_str()),
            _ => None,
        }
    }

    #[test]
    fn a_key_survives_accented_neighbours() {
        // El titulo lo escribe Claude y puede llevar acentos: cortar por
        // caracteres no alfanumericos tiene que tolerar multibyte.
        assert!(mentions_key("añadir RM-9 al índice", "RM-9"));
    }

    /// Estado en disco desechable para los tests que llegan a `save()`.
    ///
    /// La poda del registro escribe, y escribir en el `~/.local/state` real
    /// destrozaria las asignaciones del usuario que ejecuta `cargo test`.
    fn scratch_state() {
        let dir = std::env::temp_dir().join(format!("ckan-app-tests-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::env::set_var("XDG_STATE_HOME", &dir);
    }

    /// Un tablero de Jira con una asignacion ya registrada, listo para
    /// refrescar. Los tests de abajo miden que le pasa a esa asignacion.
    fn jira_app_with_assignment(pane_id: &str) -> App {
        let mut a = App::empty(Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
        }));
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: pane_id.into(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        a
    }

    /// Cuantas asignaciones quedan en el registro.
    fn assignment_count(a: &App) -> usize {
        match &a.source {
            Source::Jira(j) => j.assignments.items.len(),
            Source::Tmux => 0,
        }
    }

    #[test]
    fn a_tmux_that_does_not_answer_neither_prunes_the_registry_nor_forgets_the_live_panes() {
        // EL FALLO DE ESTA RONDA, por el camino que lo produce y no montando el
        // estado a mano. `list_pane_ids` devolvia `Vec::new()` al fallar el
        // comando, `refresh` se lo pasaba a `prune` y el registro entero se iba
        // del disco: la story quedaba huerfana, la tarjeta invitaba a pulsar `s`
        // y `s` abria un segundo pane sobre el mismo worktree. Y era
        // PERMANENTE: el vinculo story<->pane<->worktree no se recupera.
        //
        // `None` es "tmux no contesto". Con eso no se poda ni se olvida nada.
        scratch_state();
        let mut a = jira_app_with_assignment("%9999");
        a.live_panes = vec!["%9999".into()];

        a.apply_refresh(Vec::new(), None);

        assert_eq!(
            assignment_count(&a),
            1,
            "un tmux mudo no puede borrar la asignacion"
        );
        assert_eq!(
            a.live_panes,
            vec!["%9999".to_string()],
            "sin respuesta se conserva la lista anterior de panes vivos"
        );
        // Y la consecuencia visible: la tarjeta NO se pinta huerfana.
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::Silent));
    }

    #[test]
    fn a_tmux_that_answers_no_panes_does_prune_the_registry() {
        // SONDA DE CONTROL del test anterior. Sin esta mitad, el arreglo podria
        // ser "no podar nunca" —un pane muerto de verdad se quedaria vivo para
        // siempre y la pista huerfana no volveria a salir— y el test de arriba
        // pasaria igual de contento.
        //
        // `Some(vec![])` es tmux diciendo "no queda ningun pane", que es un dato
        // y no una ignorancia: ahi si se poda.
        scratch_state();
        let mut a = jira_app_with_assignment("%9999");
        a.live_panes = vec!["%9999".into()];

        a.apply_refresh(Vec::new(), Some(Vec::new()));

        assert_eq!(
            assignment_count(&a),
            0,
            "con respuesta de tmux la poda tiene que ocurrir"
        );
        assert!(a.live_panes.is_empty());
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::None));
    }

    #[test]
    fn refresh_replaces_the_live_panes_instead_of_merging_them() {
        // Hoy es correcto, pero nada lo fijaba. Si alguien cambiara la
        // asignacion por un `extend`, un pane muerto quedaria vivo PARA SIEMPRE
        // en la lista: la story nunca volveria a pintarse huerfana y la pista de
        // `s` no saldria nunca, que es justo lo contrario de lo que arreglo la
        // ronda anterior.
        scratch_state();
        let mut a = jira_app_with_assignment("%100");
        a.live_panes = vec!["%100".into(), "%101".into()];

        // tmux contesta que solo queda %101: el %100 murio.
        a.apply_refresh(Vec::new(), Some(vec!["%101".into()]));

        assert_eq!(
            a.live_panes,
            vec!["%101".to_string()],
            "la lista se REEMPLAZA por la de tmux, no se fusiona con la vieja"
        );
        assert!(
            !a.live_panes.contains(&"%100".to_string()),
            "un pane muerto no puede sobrevivir en la lista"
        );
        assert!(matches!(a.pane_for_story("RM-9"), StoryPane::None));
    }

    #[test]
    fn the_board_is_not_pruned_while_tmux_stays_silent() {
        // Mismo criterio en el otro sitio que poda: `persist` descarta las notas
        // de los panes que no estan en `self.panes`, y esa lista se queda vacia
        // cuando el comando falla. Sin la bandera, guardar cualquier cambio con
        // tmux caido borraria las notas de TODAS las sesiones.
        scratch_state();
        let mut a = App::empty(Source::Tmux);
        a.store.notes.insert(
            "%9999".into(),
            crate::store::Note {
                doing: "no me borres".into(),
                next: String::new(),
                touched: 0,
            },
        );

        a.apply_refresh(Vec::new(), None);
        a.persist();
        assert!(
            a.store.notes.contains_key("%9999"),
            "con tmux mudo la nota no puede desaparecer"
        );

        // SONDA DE CONTROL: con tmux contestando "ningun pane con marca", la
        // nota huerfana SI se descarta al guardar. Sin esta mitad el arreglo
        // podria ser "no podar nunca" y el board acumularia notas de panes que
        // se cerraron hace semanas.
        a.apply_refresh(Vec::new(), Some(Vec::new()));
        a.persist();
        assert!(
            !a.store.notes.contains_key("%9999"),
            "con respuesta de tmux la nota huerfana si se descarta"
        );
    }
}

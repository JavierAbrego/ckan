//! Estado en memoria del tablero y la logica de navegacion.

use crate::jira_board::JiraBoard;
use crate::store::{now, Note, Prompt, Store};
use crate::tmux::{self, Pane, State};
use std::collections::HashMap;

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
    /// Solo lectura: una swimlane por proyecto de Jira. No crea worktrees, no
    /// abre panes y no mueve tarjetas; muestra lo que hay en Jira.
    Jira(JiraBoard),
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
    Help,
}

pub struct App {
    /// De donde salen las tarjetas. Ver `Source`.
    pub source: Source,
    pub store: Store,
    pub panes: Vec<Pane>,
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
}

impl App {
    pub fn new() -> App {
        let mut a = App::empty(Source::Tmux);
        a.refresh();
        a
    }

    /// El tablero de Jira. La carga de stories NO se hace aqui: viene ya hecha
    /// desde `main.rs`, porque `app.rs` no habla con la red ni con `jira.rs`.
    pub fn new_jira(board: JiraBoard) -> App {
        let mut a = App::empty(Source::Jira(board));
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
        }
    }

    /// Pide una recarga del tablero de Jira. No la ejecuta: la sirve `main.rs`,
    /// que es el unico que puede llamar a la API.
    pub fn request_jira_reload(&mut self) {
        self.jira_reload_pending = true;
        self.status = "loading from Jira…".into();
    }

    /// Sustituye el tablero de Jira por uno recien cargado, conservando la
    /// posicion del cursor en lo posible. Lo llama `main.rs` tras releer la API.
    pub fn set_jira_board(&mut self, board: JiraBoard) {
        self.source = Source::Jira(board);
        self.clamp();
    }

    /// Si el tablero es de solo lectura. En modo Jira lo es: T08 muestra lo que
    /// hay en Jira y no mueve tarjetas ni escribe en ningun pane.
    pub fn is_read_only(&self) -> bool {
        matches!(self.source, Source::Jira(_))
    }

    /// Relee tmux y actualiza los contadores de tiempo por estado.
    ///
    /// Los tiempos no se pueden recuperar hacia atras: tmux no guarda desde
    /// cuando un pane tiene ese titulo. Los contamos desde que arranca el
    /// proceso, asi que al abrir el tablero todo empieza en 0.
    pub fn refresh(&mut self) {
        self.panes = tmux::list_claude_panes();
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

        // El modo continuous escribe en panes vivos. En la vista de Jira, que
        // es de solo lectura, no se conduce: el usuario abrio un tablero para
        // MIRAR sus stories y no espera que eso teclee en sus sesiones.
        match self.source {
            Source::Tmux => self.drive_continuous(),
            Source::Jira(_) => {}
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

    pub fn live_ids(&self) -> Vec<String> {
        self.panes.iter().map(|p| p.id.clone()).collect()
    }

    /// El pane de Claude que esta atendiendo una story, si lo hay.
    ///
    /// SUPUESTO FRAGIL, y aislado aqui por eso: hoy la unica pista observable de
    /// que un pane trabaja en una story es que su nombre de ventana o su titulo
    /// mencionen la clave (`RM-9`). No hay todavia un vinculo explicito porque
    /// quien lo creara es el arranque de tarea (worktree + pane), que no es de
    /// T08: esta vista es de solo lectura y no abre panes. Cuando ese vinculo
    /// exista, se sustituye esta funcion y nada mas.
    ///
    /// La clave se busca como palabra completa: sin eso, `RM-1` casaria dentro
    /// de `RM-12` y la tarjeta equivocada se marcaria como atendida.
    pub fn pane_for_story(&self, key: &str) -> Option<&Pane> {
        self.panes
            .iter()
            .find(|p| mentions_key(&p.window, key) || mentions_key(&p.title, key))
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
            Source::Jira(b) => (0..b.lanes.len()).collect(),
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
            Source::Jira(b) => b.stories(lane, col).len(),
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
                Source::Jira(b) => {
                    for i in 0..b.stories(lane, col).len() {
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

    /// Corta en seco una accion que muta el tablero cuando la fuente es de solo
    /// lectura, y lo dice. Devuelve `true` si hay que abortar.
    ///
    /// `main.rs` ya no ata esas teclas en modo Jira, asi que esto es la segunda
    /// linea. Vale la pena: el indice de la seleccion apunta a las stories de la
    /// lane, no a `self.panes`, asi que una accion que se colase indexaria una
    /// lista que no es la suya. Un mensaje es mejor que un panico.
    fn deny_if_read_only(&mut self) -> bool {
        if self.is_read_only() {
            self.status = "the Jira board is read-only — [r] reloads it, [q] quits".into();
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
        let ids = self.live_ids();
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

    #[test]
    fn a_key_survives_accented_neighbours() {
        // El titulo lo escribe Claude y puede llevar acentos: cortar por
        // caracteres no alfanumericos tiene que tolerar multibyte.
        assert!(mentions_key("añadir RM-9 al índice", "RM-9"));
    }
}

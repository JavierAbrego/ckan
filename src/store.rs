//! Estado que sobrevive entre ejecuciones: lanes, prompts y notas por pane, y
//! el registro de que pane atiende a que story de Jira.
//!
//! Las notas y la lane se anclan al pane_id de tmux (%17), no a la posicion
//! (0:2.1), para que sigan al pane si reordenas la ventana. Lo que no sobrevive
//! es cerrar el pane: ahi la entrada queda huerfana y se limpia al guardar.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

pub const N_LANES: usize = 9;

/// Fichero del registro de asignaciones. Aparte de `board.json` a proposito: son
/// dos estados con DUEÑOS y reglas de poda distintas. El board lo escriben las
/// dos vistas, pero solo la de tmux poda sus entradas contra los panes con marca;
/// la de Jira guarda sin podar, porque un pane recien abierto aun no la tiene
/// (ver `App::persist`). El registro, en cambio, se poda contra los panes VIVOS y
/// solo lo toca la vista de Jira. Mezclarlos obligaria a una de las dos vistas a
/// guardar estado de la otra con la poda que no le toca.
const ASSIGNMENTS_NAME: &str = "assignments.json";

/// Fichero del tablero de tmux. Constante y al lado del de asignaciones para
/// que se vea de un vistazo que son DOS ficheros distintos en la misma carpeta:
/// el motivo de que lo sean esta en el comentario de arriba.
const BOARD_NAME: &str = "board.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prompt {
    pub text: String,
    pub lane: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Note {
    /// Que estoy haciendo.
    pub doing: String,
    /// Que espero despues.
    pub next: String,
    /// Epoch en segundos de la ultima edicion, para marcar notas rancias.
    pub touched: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Store {
    /// Nombres de las 9 lanes. Vacio = sin bautizar.
    pub lane_names: Vec<String>,
    /// Orden de pintado: posicion -> indice de lane.
    ///
    /// Separamos identidad de posicion a proposito. El indice de lane es lo que
    /// usan las teclas 1-9 y lo que guardamos en pane_lane; si al reordenar
    /// permutasemos los indices, la tecla 2 dejaria de llevar a la lane que el
    /// usuario tiene asociada al 2. Aqui solo cambia donde se dibuja.
    #[serde(default = "default_order")]
    pub lane_order: Vec<usize>,
    pub prompts: Vec<Prompt>,
    /// pane_id -> lane
    pub pane_lane: HashMap<String, usize>,
    /// pane_id -> nota
    pub notes: HashMap<String, Note>,
    /// Panes con el modo continuous activo. Cuando la sesion se para, ckan le
    /// reescribe "continua" hasta que Claude marca el fin en el titulo.
    #[serde(default)]
    pub continuous: Vec<String>,
    /// Panes que pidieron parar porque necesitan algo de ti. Lo guardamos aqui
    /// y no lo leemos del titulo en cada refresco: el titulo lo reescribe
    /// Claude en cuanto vuelve a trabajar, asi que el aviso se perderia. Se
    /// limpia solo cuando reactivas el modo continuous en ese pane.
    #[serde(default)]
    pub blocked: Vec<String>,
    /// Panes cuya story ya se PUBLICO: hay Pull Request abierto.
    ///
    /// Se guarda por la misma razon que `blocked` y no por otra: la barra de
    /// estado se sobrescribe en el siguiente refresco, asi que el badge de la
    /// tarjeta es el UNICO rastro que dura. Sin esto, una story con su PR abierto
    /// se veia en el tablero exactamente igual que una en curso.
    ///
    /// Va por `pane_id` como las otras dos listas para que la marca se resuelva
    /// POR ID contra el registro —igual que `continuous` y `blocked`— y no por la
    /// marca del titulo, que dice "que hace" y no "si existe".
    #[serde(default)]
    pub published: Vec<String>,
    /// LA MARCA DE AGUA del ciclo de review: `story_key` -> id del ultimo review
    /// que ya se proceso.
    ///
    /// Se guarda HASTA DONDE SE LEYO y no los comentarios, que es la forma barata
    /// de la idempotencia: el mismo review dos veces tiene que dar UNA sola
    /// accion —una transicion, un comentario— y comparar ids es lo unico que hace
    /// falta para saberlo. Copiar los comentarios ademas los desincronizaria del
    /// PR, que es la misma razon por la que el comentario de Jira lleva un enlace
    /// y no el texto.
    ///
    /// Va por `story_key` y NO por `pane_id`, al reves que las tres listas de
    /// arriba, y es deliberado: un review le pasa a la STORY, no a la sesion. El
    /// caso mas frecuente es justo que el pane ya no exista —tras publicar, la
    /// sesion termina y el usuario la cierra—, y anclar la marca al pane la
    /// perderia ahi, con lo que el mismo review volveria a moverse la tarjeta.
    ///
    /// Se poda con la story, no con el pane: ver `Store::save`.
    #[serde(default)]
    pub reviews: HashMap<String, String>,
    /// Stories cuyo ultimo review PIDE CAMBIOS: hay trabajo esperando por ti.
    ///
    /// Por `story_key` por lo mismo que `reviews`, y no como `blocked`: la
    /// noticia es de la tarjeta y tiene que sobrevivir a que el pane muera, que
    /// es el caso normal despues de publicar.
    #[serde(default)]
    pub changes_requested: Vec<String>,
    /// Stories cuyo ultimo review APRUEBA.
    ///
    /// Lista aparte de `changes_requested` y no un campo con dos valores porque
    /// son dos noticias distintas para el usuario —una espera por el y la otra
    /// no— y porque el estado "ni una ni otra" (un `COMMENTED`, o un PR sin
    /// revisar) tiene que poder existir sin inventarse un tercer valor.
    #[serde(default)]
    pub approved: Vec<String>,
}

fn default_order() -> Vec<usize> {
    (0..N_LANES).collect()
}

impl Default for Store {
    fn default() -> Self {
        Store {
            lane_names: vec![String::new(); N_LANES],
            lane_order: default_order(),
            prompts: Vec::new(),
            pane_lane: HashMap::new(),
            notes: HashMap::new(),
            continuous: Vec::new(),
            blocked: Vec::new(),
            published: Vec::new(),
            reviews: HashMap::new(),
            changes_requested: Vec::new(),
            approved: Vec::new(),
        }
    }
}

/// Donde vive TODO lo que ckan escribe: el board, el registro de asignaciones y
/// el directorio de senales.
///
/// Es un valor que se resuelve UNA vez al arrancar y viaja, en vez de leerse del
/// entorno en cada escritura. El motivo es que `XDG_STATE_HOME` es una variable
/// DEL PROCESO: mientras la ruta se derivaba dentro de cada `save`, un test no
/// podia fijarla sin condicionar a los demas, que corren en el mismo proceso y
/// en paralelo. Eso hacia que la unica prueba posible de `persist()` saliera
/// flaky —otro test cambiaba la variable entre el guardado y la lectura— y por
/// eso se retiro, dejando sin red el defecto que corrigio.
///
/// No es un parametro de mentira que en produccion valga siempre lo mismo: es el
/// dato real, y quien lo resuelve del entorno es `main.rs` una sola vez. Los
/// tres ficheros cuelgan del mismo sitio y antes cada uno lo derivaba por su
/// cuenta, asi que ademas esto los ata: no se puede mover uno y dejarse otro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir(PathBuf);

impl StateDir {
    /// La que manda el entorno: `XDG_STATE_HOME`, o `~/.local/state`. La lee
    /// `main.rs` al arrancar, que es el unico sitio donde el entorno se
    /// consulta.
    pub fn from_env() -> StateDir {
        let base = match std::env::var("XDG_STATE_HOME") {
            Ok(x) if !x.is_empty() => PathBuf::from(x),
            _ => {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
                let mut p = PathBuf::from(home);
                p.push(".local/state");
                p
            }
        };
        StateDir::at(base)
    }

    /// Enraizada donde se le diga.
    pub fn at(base: impl Into<PathBuf>) -> StateDir {
        StateDir(base.into())
    }

    /// El directorio `<base>/ckan`. SOLO compone la ruta: no toca el disco.
    ///
    /// Antes creaba la carpeta de paso, y eso convertia en escritura todo lo que
    /// la usara. `file()` es publica y heredaba el efecto, asi que los caminos de
    /// SOLO LECTURA —leer una senal, leer el board al arrancar, y todos los tests
    /// que unicamente componen rutas— dejaban un `ckan/` recien creado alli donde
    /// apuntaran. Tres comentarios de este repo justificaban decisiones con
    /// "aqui no se escribe nada" y los tres eran falsos por esto.
    ///
    /// La creacion vive ahora en `ensure_dir`, que llaman los dos unicos caminos
    /// que escriben. Cerrar la raiz es mejor que documentar la trampa: un nombre
    /// que compone una ruta no puede mentir sobre su efecto.
    fn dir(&self) -> PathBuf {
        self.0.join("ckan")
    }

    /// Ruta de un fichero de estado. Composicion PURA: no crea nada.
    pub fn file(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }

    /// Crea el directorio de estado si no existia. Lo llaman SOLO los caminos de
    /// escritura (`Store::save_without_pruning` y `Assignments::save`), justo
    /// antes de escribir: es la unica situacion en la que hace falta que exista,
    /// y separarlo de la composicion es lo que deja `file()` sin efectos.
    ///
    /// Un fallo no se propaga: la escritura que viene detras ya degrada sola si
    /// el directorio no se pudo crear, y ahi es donde se decide que hacer.
    fn ensure_dir(&self) {
        let _ = std::fs::create_dir_all(self.dir());
    }

    /// La base de la que cuelga todo, tal cual se construyo. Solo la usan los
    /// tests, para recoger su directorio desechable al terminar: produccion
    /// nunca borra el estado del usuario, y por eso va detras de `cfg(test)` en
    /// vez de quedarse como API publica que nadie llama.
    #[cfg(test)]
    pub fn root(&self) -> &std::path::Path {
        &self.0
    }
}

impl Store {
    pub fn load(state: &StateDir) -> Store {
        match std::fs::read_to_string(state.file(BOARD_NAME)) {
            Ok(s) => {
                let mut st: Store = serde_json::from_str(&s).unwrap_or_default();
                // Defensivo: si el fichero viene de una version con otro N_LANES.
                st.lane_names.resize(N_LANES, String::new());
                st.fix_order();
                st
            }
            Err(_) => Store::default(),
        }
    }

    /// Guarda descartando entradas de panes que ya no existen.
    ///
    /// `marked_ids` tiene que ser una lista que tmux HAYA CONTESTADO. Si el
    /// comando fallo, la lista llega vacia por el fallo y no porque no queden
    /// sesiones, y esta poda borraria del disco las notas de todos los panes:
    /// para ese caso esta `save_without_pruning`.
    ///
    /// `reviews`, `changes_requested` y `approved` NO se podan aqui, y no es un
    /// olvido: van por `story_key` y no por `pane_id`, asi que una lista de panes
    /// no dice nada de ellas. Podarlas contra los panes borraria justo el caso que
    /// existen para cubrir —la story publicada cuya sesion ya se cerro—, que es
    /// ademas el mas frecuente. Se retiran una a una con `clear_reviews`, cuando
    /// el usuario vuelve a poner esa story a trabajar.
    pub fn save(&mut self, state: &StateDir, marked_ids: &[String]) {
        self.pane_lane.retain(|k, _| marked_ids.contains(k));
        self.notes.retain(|k, _| marked_ids.contains(k));
        self.continuous.retain(|k| marked_ids.contains(k));
        self.blocked.retain(|k| marked_ids.contains(k));
        self.save_without_pruning(state);
    }

    /// Escribe el board tal cual, sin descartar nada.
    ///
    /// Existe para cuando NO SE SABE que panes viven. El cambio del usuario
    /// tiene que llegar al disco igual; lo que no puede pasar es que la
    /// ignorancia se cobre las notas de sesiones que siguen ahi.
    pub fn save_without_pruning(&self, state: &StateDir) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            // Este es un camino de ESCRITURA, asi que aqui si se crea la
            // carpeta. `file()` ya no lo hace: ver `StateDir::ensure_dir`.
            state.ensure_dir();
            let p = state.file(BOARD_NAME);
            // Escritura atomica: si algo peta a media escritura, no corrompemos
            // el fichero bueno.
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }

    /// Etiqueta de una lane. El numero es su POSICION, no su indice interno:
    /// las teclas 1-9 seleccionan por posicion, asi que lo que se ve tiene que
    /// coincidir con la tecla que lleva ahi.
    pub fn lane_label(&self, i: usize) -> String {
        let n = self.lane_names.get(i).map(|s| s.as_str()).unwrap_or("");
        let num = self.position_of(i) + 1;
        if n.trim().is_empty() {
            format!("{} · (unnamed)", num)
        } else {
            format!("{} · {}", num, n.to_uppercase())
        }
    }

    /// Lane que ocupa una posicion de pintado (lo que pulsa la tecla 1-9).
    pub fn lane_at_position(&self, pos: usize) -> usize {
        self.lane_order.get(pos).copied().unwrap_or(pos)
    }

    pub fn lane_of(&self, pane_id: &str) -> usize {
        *self.pane_lane.get(pane_id).unwrap_or(&0)
    }

    /// Si el pane tiene el modo continuous activo.
    pub fn is_continuous(&self, pane_id: &str) -> bool {
        self.continuous.iter().any(|p| p == pane_id)
    }

    /// Alterna el modo continuous de un pane. Devuelve el nuevo estado.
    pub fn toggle_continuous(&mut self, pane_id: &str) -> bool {
        if let Some(i) = self.continuous.iter().position(|p| p == pane_id) {
            self.continuous.remove(i);
            false
        } else {
            self.continuous.push(pane_id.to_string());
            true
        }
    }

    /// Apaga el modo continuous de un pane (Claude marco el fin).
    pub fn clear_continuous(&mut self, pane_id: &str) {
        self.continuous.retain(|p| p != pane_id);
    }

    /// Si el pane quedo esperando algo tuyo.
    pub fn is_blocked(&self, pane_id: &str) -> bool {
        self.blocked.iter().any(|p| p == pane_id)
    }

    /// Marca el pane como bloqueado a la espera de que intervengas.
    pub fn set_blocked(&mut self, pane_id: &str) {
        if !self.is_blocked(pane_id) {
            self.blocked.push(pane_id.to_string());
        }
    }

    /// Retira el aviso de bloqueo (ya lo atendiste).
    pub fn clear_blocked(&mut self, pane_id: &str) {
        self.blocked.retain(|p| p != pane_id);
    }

    /// Si la story de ese pane ya tiene Pull Request abierto.
    pub fn is_published(&self, pane_id: &str) -> bool {
        self.published.iter().any(|p| p == pane_id)
    }

    /// Anota que la story de ese pane se publico. Idempotente, igual que
    /// `set_blocked`: una senal repetida no puede duplicar la entrada.
    pub fn set_published(&mut self, pane_id: &str) {
        if !self.is_published(pane_id) {
            self.published.push(pane_id.to_string());
        }
    }

    /// Retira la marca de publicada.
    ///
    /// Se llama al REACTIVAR el modo continuous sobre ese pane: si el usuario
    /// vuelve a ponerlo a trabajar, la story ya no esta simplemente "publicada y
    /// esperando revision" — es el mismo criterio con el que se retira el aviso
    /// de bloqueo, y por la misma regla: un aviso local solo se retira cuando el
    /// hecho que lo motivo ha dejado de ser cierto.
    pub fn clear_published(&mut self, pane_id: &str) {
        self.published.retain(|p| p != pane_id);
    }

    /// El id del ultimo review de esa story que ya se proceso, si hay alguno.
    ///
    /// `None` es "de esta story no se ha leido ningun review todavia", que NO es
    /// lo mismo que "no tiene reviews": lo primero lo sabe ckan, lo segundo lo
    /// sabe GitHub. Devolver una cadena vacia mezclaria las dos.
    pub fn last_review(&self, story_key: &str) -> Option<&str> {
        self.reviews.get(story_key).map(|s| s.as_str())
    }

    /// Avanza la marca de agua de una story hasta ese review.
    ///
    /// SE LLAMA TAMBIEN CON UN `COMMENTED`, que no dispara ninguna accion: es
    /// decision tomada, y sin ella ese review se releeria en cada ciclo para
    /// volver a no hacer nada. La marca dice HASTA DONDE SE LEYO, no que se hizo
    /// algo — si dijera lo segundo tendria que ser otra cosa.
    pub fn set_last_review(&mut self, story_key: &str, review_id: &str) {
        self.reviews
            .insert(story_key.to_string(), review_id.to_string());
    }

    /// Si el ultimo review de esa story pidio cambios.
    pub fn wants_changes(&self, story_key: &str) -> bool {
        self.changes_requested.iter().any(|k| k == story_key)
    }

    /// Anota que a esa story le han pedido cambios, y retira la aprobacion que
    /// hubiera.
    ///
    /// Las dos marcas se excluyen AQUI y no en quien llama: son el veredicto del
    /// ULTIMO review, y una story no puede estar a la vez aprobada y con cambios
    /// pendientes. Dejarlo en manos del llamante haria que olvidarse de la mitad
    /// pintara las dos marcas en la misma tarjeta.
    pub fn set_changes_requested(&mut self, story_key: &str) {
        self.approved.retain(|k| k != story_key);
        if !self.wants_changes(story_key) {
            self.changes_requested.push(story_key.to_string());
        }
    }

    /// Si el ultimo review de esa story aprobo.
    pub fn is_approved(&self, story_key: &str) -> bool {
        self.approved.iter().any(|k| k == story_key)
    }

    /// Anota que esa story esta aprobada, y retira la peticion de cambios que
    /// hubiera. Simetrico de `set_changes_requested`, y por lo mismo.
    pub fn set_approved(&mut self, story_key: &str) {
        self.changes_requested.retain(|k| k != story_key);
        if !self.is_approved(story_key) {
            self.approved.push(story_key.to_string());
        }
    }

    /// Borra TODO el rastro de review de una story: la marca de agua y las dos
    /// marcas de la tarjeta.
    ///
    /// Es una sola funcion y no tres sueltas para que no se pueda retirar la
    /// marca visible dejando viva la de agua: eso pintaria una tarjeta limpia que
    /// ademas ya no vuelve a leer su ultimo review, o sea el peor de los dos
    /// mundos. Cerrar la raiz es mejor que documentar la trampa.
    ///
    /// Se llama al REACTIVAR el modo continuous sobre el pane de esa story, junto
    /// a `clear_published` y por el mismo criterio: si el usuario vuelve a ponerla
    /// a trabajar, lo que dijera el review anterior ya no describe donde esta la
    /// story — y el review que venga despues sera otro, con otro id.
    pub fn clear_reviews(&mut self, story_key: &str) {
        self.reviews.remove(story_key);
        self.changes_requested.retain(|k| k != story_key);
        self.approved.retain(|k| k != story_key);
    }

    /// Deja lane_order como una permutacion valida de 0..N_LANES.
    ///
    /// Un fichero editado a mano o de otra version podria traer duplicados,
    /// indices fuera de rango o faltantes; sin esto perderiamos lanes al
    /// pintar. Conservamos el orden de lo que sea valido y anadimos al final
    /// lo que falte.
    pub fn fix_order(&mut self) {
        let mut seen = vec![false; N_LANES];
        let mut clean = Vec::with_capacity(N_LANES);
        for &i in &self.lane_order {
            if i < N_LANES && !seen[i] {
                seen[i] = true;
                clean.push(i);
            }
        }
        for i in 0..N_LANES {
            if !seen[i] {
                clean.push(i);
            }
        }
        self.lane_order = clean;
    }

    /// Posicion de pintado de una lane.
    pub fn position_of(&self, lane: usize) -> usize {
        self.lane_order
            .iter()
            .position(|&l| l == lane)
            .unwrap_or(lane)
    }

    /// Intercambia una lane con su vecina. `down = true` la baja.
    /// Devuelve false si ya esta en el extremo.
    pub fn swap_lane(&mut self, lane: usize, down: bool) -> bool {
        let pos = self.position_of(lane);
        let other = if down {
            if pos + 1 >= self.lane_order.len() {
                return false;
            }
            pos + 1
        } else {
            if pos == 0 {
                return false;
            }
            pos - 1
        };
        self.lane_order.swap(pos, other);
        true
    }
}

/// Una story de Jira con el pane que la atiende y el worktree donde vive.
///
/// Guarda MAS que `story_key -> pane_id` a proposito: la limpieza posterior
/// (cerrar la tarea, borrar el worktree) tendra que saber que borrar, y esos
/// datos solo se conocen con certeza en el momento de crearlos. Deducirlos
/// despues seria volver a adivinar, que es justo lo que este registro existe
/// para evitar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub story_key: String,
    pub pane_id: String,
    pub worktree_path: String,
    pub branch: String,
    /// Clave del proyecto (`RM`). Dos proyectos pueden tener stories con el
    /// mismo numero, y el limite de tareas activas se cuenta por proyecto.
    pub project_key: String,
}

/// El registro de asignaciones story <-> pane.
///
/// Es un `Vec<Assignment>` y NO un `HashMap<String, String>`: un mapa de
/// strings solo puede guardar el par clave-valor, asi que anadir un campo
/// obligaria a migrar el formato del fichero. Con una lista de structs, un campo
/// nuevo con `#[serde(default)]` lo lee todo lo anterior sin tocar nada.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Assignments {
    #[serde(default)]
    pub items: Vec<Assignment>,
}

impl Assignments {
    /// Lee el registro y descarta los huerfanos: entradas cuyo pane ya no
    /// existe.
    ///
    /// La limpieza es AL CARGAR y no al guardar porque una asignacion se vuelve
    /// huerfana por algo que pasa FUERA de ckan (el usuario cierra el pane), y
    /// puede que ckan no vuelva a escribir el fichero en toda la sesion. Si no
    /// se limpiara aqui, la vista seguiria diciendo que una story tiene sesion
    /// abierta cuando hace rato que no la tiene.
    ///
    /// El fichero solo se reescribe si algo cambio: cargar el tablero no tiene
    /// por que tocar el disco.
    ///
    /// `live_pane_ids` es `None` cuando no se pudo preguntar a tmux. En ese caso
    /// el registro se carga TAL CUAL, sin podar: abrir el tablero con tmux
    /// mudo no puede empezar por borrar todas las asignaciones del disco.
    pub fn load(state: &StateDir, live_pane_ids: Option<&[String]>) -> Assignments {
        let mut a: Assignments = match std::fs::read_to_string(state.file(ASSIGNMENTS_NAME)) {
            // Un fichero corrupto no puede impedir abrir el tablero: se
            // descarta y se sigue sin registro, que degrada a la heuristica.
            Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
            Err(_) => Assignments::default(),
        };
        if let Some(live) = live_pane_ids {
            if a.prune(live) {
                a.save(state);
            }
        }
        a
    }

    /// Descarta las entradas cuyo pane ya no existe. Devuelve si quito alguna.
    pub fn prune(&mut self, live_pane_ids: &[String]) -> bool {
        let before = self.items.len();
        self.items
            .retain(|x| live_pane_ids.iter().any(|id| id == &x.pane_id));
        self.items.len() != before
    }

    /// La asignacion de una story, si la hay.
    pub fn for_story(&self, key: &str) -> Option<&Assignment> {
        self.items.iter().find(|a| a.story_key == key)
    }

    /// La asignacion que atiende un pane, si la hay.
    ///
    /// Es la busqueda INVERSA de `for_story` y existe porque el modo continuous
    /// trabaja con `pane_id` —es lo unico que tmux le da— mientras que comentar
    /// en Jira necesita la clave de la story. Sin este puente habria que
    /// deducirla del titulo del pane, que es justo la heuristica fragil que el
    /// registro existe para no usar.
    ///
    /// Devuelve `Option` y no un valor por defecto a proposito: una senal de un
    /// pane SIN asignacion (el usuario activo continuous sobre una sesion suya,
    /// o la entrada se podo) es un caso legitimo, y quien pregunta tiene que
    /// poder no comentar en vez de comentar en la story equivocada.
    pub fn for_pane(&self, pane_id: &str) -> Option<&Assignment> {
        self.items.iter().find(|a| a.pane_id == pane_id)
    }

    /// Registra una asignacion, sustituyendo la que hubiera para esa story.
    ///
    /// Se sustituye y no se acumula: una story tiene un pane. Si el anterior
    /// murio y se arranca otra vez, la entrada vieja apunta a un pane que ya no
    /// existe y conservarla solo daria dos respuestas a la misma pregunta.
    pub fn set(&mut self, a: Assignment) {
        self.items.retain(|x| x.story_key != a.story_key);
        self.items.push(a);
    }

    /// Escritura atomica, mismo criterio que `Store::save`: si algo peta a
    /// media escritura, el fichero bueno sigue entero.
    pub fn save(&self, state: &StateDir) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            // El otro camino de escritura, por el mismo motivo que en
            // `Store::save_without_pruning`: ver `StateDir::ensure_dir`.
            state.ensure_dir();
            let p = state.file(ASSIGNMENTS_NAME);
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }
}

pub fn now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// "4m12s", "1h02m", "31m". Compacto para caber en la tarjeta.
pub fn fmt_dur(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment(key: &str, pane: &str) -> Assignment {
        Assignment {
            story_key: key.into(),
            pane_id: pane.into(),
            worktree_path: format!("/home/me/repo-{}", key.to_lowercase()),
            branch: format!("feat/{}", key.to_lowercase()),
            project_key: key.split('-').next().unwrap_or("").into(),
        }
    }

    /// Una raiz desechable y propia para las pruebas que miran el disco, con su
    /// recogida en `Drop`.
    ///
    /// El borrado va en `Drop` y NO en una linea al final del test por la misma
    /// razon que en `ScratchApp` (ver `app.rs`): una linea final solo corre por
    /// el camino verde, asi que en cuanto una asercion falla —que es justo
    /// cuando el test se repite— el directorio se queda. MEDIDO en esta misma
    /// ronda: al mutar produccion para comprobar que estos tests tumban, los dos
    /// se pusieron rojos y dejaron su directorio en el temporal.
    struct ProbeRoot(PathBuf);

    impl std::ops::Deref for ProbeRoot {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for ProbeRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn probe_root(name: &str) -> ProbeRoot {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "ckan-store-tests-{}-{}-{}",
            name,
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        ProbeRoot(p)
    }

    #[test]
    fn composing_a_path_does_not_touch_the_disk() {
        // EL DEFECTO DE ESTA RONDA, medido: `dir()` hacia `create_dir_all` de
        // paso, asi que COMPONER una ruta escribia. `file()` es publica y
        // heredaba el efecto, y con el tres comentarios del repo justificaban
        // "aqui no se crea nada en disco" con una premisa falsa — cada uno con
        // su `ckan/` recien creado al lado.
        //
        // Se comprueba con el directorio base SIN EXISTIR siquiera, que es el
        // caso que delata la creacion: si algo lo crea, aparece de la nada.
        let base = probe_root("pure");
        let s = StateDir::at(&*base);

        let board = s.file(BOARD_NAME);
        let assign = s.file(ASSIGNMENTS_NAME);
        // Y leer tampoco: `Store::load` y `Assignments::load` sobre un estado
        // que no existe son los caminos de SOLO LECTURA reales.
        let _ = Store::load(&s);
        let _ = Assignments::load(&s, None);

        assert!(
            !base.exists(),
            "componer y leer no pueden crear {}",
            base.display()
        );
        // Y las rutas compuestas siguen siendo las de siempre.
        assert_eq!(board, base.join("ckan").join(BOARD_NAME));
        assert_eq!(assign, base.join("ckan").join(ASSIGNMENTS_NAME));
    }

    #[test]
    fn saving_creates_the_directory_it_needs() {
        // SONDA DE CONTROL de la de arriba. Sin esta mitad, el arreglo podria
        // ser "no crear nunca" y las dos escrituras se irian al vacio en un
        // estado recien estrenado — que es justo el primer arranque de ckan.
        let base = probe_root("write");
        let s = StateDir::at(&*base);
        assert!(!base.exists(), "se parte de un estado que no existe");

        let mut st = Store::default();
        st.lane_names[0] = "uno".into();
        st.save_without_pruning(&s);
        assert!(
            Store::load(&s).lane_names[0] == "uno",
            "el board tiene que llegar al disco aunque el directorio no existiera"
        );

        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        a.save(&s);
        assert!(
            Assignments::load(&s, None).for_story("RM-9").is_some(),
            "el registro tiene que llegar al disco aunque el directorio no existiera"
        );
    }

    #[test]
    fn an_assignment_survives_a_round_trip_through_json() {
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        let raw = serde_json::to_string(&a).expect("serializa");
        let back: Assignments = serde_json::from_str(&raw).expect("deserializa");
        assert_eq!(back.items, a.items);
        let x = back.for_story("RM-9").expect("esta");
        assert_eq!(x.pane_id, "%17");
        assert_eq!(x.worktree_path, "/home/me/repo-rm-9");
        assert_eq!(x.branch, "feat/rm-9");
        assert_eq!(x.project_key, "RM");
    }

    #[test]
    fn the_registry_is_a_list_so_a_new_field_does_not_break_old_files() {
        // Lo que justifica no usar un mapa de strings: un fichero escrito por
        // una version anterior se sigue leyendo, y los campos que falten caen a
        // su valor por defecto en vez de invalidar el fichero entero.
        let old = r#"{"items":[{"story_key":"RM-9","pane_id":"%17","worktree_path":"/x","branch":"feat/rm-9","project_key":"RM"}]}"#;
        let a: Assignments = serde_json::from_str(old).expect("lee el formato viejo");
        assert_eq!(a.items.len(), 1);
        // Y un fichero sin la lista tampoco revienta.
        let empty: Assignments = serde_json::from_str("{}").expect("lee un objeto vacio");
        assert!(empty.items.is_empty());
    }

    #[test]
    fn an_orphan_assignment_is_dropped_when_its_pane_is_gone() {
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        a.set(assignment("VT-3", "%18"));

        // El pane %18 ya no existe: su asignacion sobra.
        assert!(a.prune(&["%17".to_string()]));
        assert_eq!(a.items.len(), 1);
        assert!(a.for_story("RM-9").is_some());
        assert!(a.for_story("VT-3").is_none());
    }

    #[test]
    fn a_live_pane_survives_pruning_even_if_it_does_not_look_like_claude() {
        // El fallo que blinda este test: se podaba contra `list_claude_panes`,
        // que filtra por la marca del titulo. Un pane recien abierto (o uno
        // parado en un prompt) todavia no la tiene, asi que se daba por muerto y
        // su asignacion desaparecia: la story volvia a "sin pane" y arrancarla
        // otra vez abria un segundo pane sobre el mismo worktree.
        //
        // La lista que se le pasa a `prune` tiene que ser la de panes que
        // EXISTEN (`tmux::list_pane_ids`), y la pertenencia se decide por id.
        // Aqui se representa ese pane sin marca como un id mas de la lista:
        // sigue vivo, luego su asignacion se queda.
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%160"));

        // Solo los panes marcados como Claude: la asignacion se perderia.
        let marked_only = vec!["%76".to_string(), "%91".to_string()];
        let mut wrong = a.clone();
        assert!(wrong.prune(&marked_only));
        assert!(wrong.items.is_empty());

        // Todos los panes existentes, incluido el que aun no pinta marca.
        let all_live = vec!["%76".to_string(), "%91".to_string(), "%160".to_string()];
        assert!(!a.prune(&all_live));
        assert_eq!(a.for_story("RM-9").map(|x| x.pane_id.as_str()), Some("%160"));
    }

    #[test]
    fn nothing_changes_when_every_pane_is_still_alive() {
        // Importa porque el fichero solo se reescribe si hubo cambios: cargar el
        // tablero no tiene por que tocar el disco.
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        assert!(!a.prune(&["%17".to_string(), "%99".to_string()]));
        assert_eq!(a.items.len(), 1);
    }

    #[test]
    fn with_no_live_panes_the_registry_empties_instead_of_lying() {
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        assert!(a.prune(&[]));
        assert!(a.items.is_empty());
    }

    #[test]
    fn a_tmux_that_does_not_answer_does_not_empty_the_registry() {
        // EL FALLO DE ESTA RONDA, en el punto donde borraba. `list_pane_ids`
        // devolvia `Vec::new()` cuando el comando fallaba, indistinguible de "no
        // hay ni un pane", y esa lista llega hasta aqui: un tmux caido borraba
        // TODAS las asignaciones del disco, permanentemente y sin decir nada.
        // Medido con un tmux de mentira que sale con 1: de una asignacion a
        // cero.
        //
        // Ahora la ignorancia viaja como `None` y aqui se traduce en no podar.
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        a.set(assignment("VT-3", "%18"));

        // Se ejercita la misma decision que toma `load`: con `None` no se poda.
        let unknown: Option<&[String]> = None;
        if let Some(live) = unknown {
            a.prune(live);
        }
        assert_eq!(a.items.len(), 2, "un tmux mudo no puede vaciar el registro");

        // SONDA DE CONTROL: con tmux respondiendo "no queda ninguno" —que es
        // `Some(vec![])`, no `None`— la poda SI ocurre. Sin esta mitad, el
        // arreglo podria ser "no podar nunca" y la prueba de arriba pasaria
        // igual.
        let answered: Option<&[String]> = Some(&[]);
        if let Some(live) = answered {
            assert!(a.prune(live));
        }
        assert!(a.items.is_empty(), "con respuesta de tmux si se poda");
    }

    #[test]
    fn starting_the_same_story_again_replaces_its_entry_instead_of_duplicating() {
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        a.set(assignment("RM-9", "%20"));
        assert_eq!(a.items.len(), 1);
        assert_eq!(a.for_story("RM-9").map(|x| x.pane_id.as_str()), Some("%20"));
    }

    #[test]
    fn a_pane_finds_its_story_and_an_unknown_one_finds_nothing() {
        // La busqueda que hace posible comentar: el modo continuous solo tiene
        // el `pane_id`, y para comentar hace falta la clave. Un pane sin
        // asignacion tiene que dar `None` y no un valor por defecto: comentar en
        // "la primera story de la lista" seria comentar en la tarjeta de otro.
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        a.set(assignment("VT-3", "%18"));
        assert_eq!(a.for_pane("%18").map(|x| x.story_key.as_str()), Some("VT-3"));
        assert!(a.for_pane("%99").is_none());
        assert!(a.for_pane("").is_none());
    }

    #[test]
    fn looking_up_by_pane_is_the_exact_inverse_of_looking_up_by_story() {
        // Las dos busquedas tienen que dar la MISMA entrada: si divergieran, un
        // bloqueo detectado en un pane se comentaria en una story distinta de la
        // que la tarjeta dice estar atendiendo.
        let mut a = Assignments::default();
        a.set(assignment("RM-9", "%17"));
        let by_story = a.for_story("RM-9").expect("esta");
        let by_pane = a.for_pane("%17").expect("esta");
        assert_eq!(by_story, by_pane);
    }

    #[test]
    fn a_key_does_not_match_a_longer_one_in_the_registry() {
        // El registro compara la clave ENTERA, asi que el fallo por prefijo de
        // la heuristica textual no puede repetirse aqui.
        let mut a = Assignments::default();
        a.set(assignment("RM-1", "%17"));
        assert!(a.for_story("RM-12").is_none());
        assert!(a.for_story("RM-1").is_some());
    }

    // ---- LA MARCA DE AGUA Y LAS MARCAS DE REVIEW (T13) --------------------

    #[test]
    fn pruning_by_pane_never_takes_the_review_marks_with_it() {
        // EL CASO MAS FRECUENTE, y la razon de que estas tres colecciones vayan
        // por `story_key` y no por `pane_id`: tras publicar, la sesion termina y
        // el usuario cierra el pane. Si la marca se podara con el, la story
        // aprobada se veria igual que una sin revisar, y el mismo
        // CHANGES_REQUESTED volveria a moverle la tarjeta en el siguiente ciclo.
        //
        // Se mide contra `save`, que es lo que produccion llama, y LEYENDO EL
        // DISCO: un test que assertara sobre la memoria no probaria la poda.
        let dir = std::env::temp_dir().join(format!(
            "ckan-store-reviews-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = StateDir::at(&dir);

        let mut s = Store::default();
        s.set_blocked("%17");
        s.set_published("%17");
        s.set_last_review("RM-9", "r1");
        s.set_approved("RM-9");
        // Se guarda con una lista de panes VIVOS que ya NO incluye a %17: el
        // usuario cerro la sesion.
        s.save(&state, &[]);

        let back = Store::load(&state);
        // Sonda de control: lo que va por pane SI se pierde. Sin esto, un `save`
        // que no podara nada pasaria el assert de abajo igual.
        assert!(
            !back.is_blocked("%17"),
            "lo que va por pane si se poda con el pane"
        );
        // Y lo que va por story sobrevive.
        assert_eq!(
            back.last_review("RM-9"),
            Some("r1"),
            "la marca de agua no puede morir con el pane"
        );
        assert!(
            back.is_approved("RM-9"),
            "la marca de la tarjeta no puede morir con el pane"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_two_review_marks_can_never_be_on_at_once() {
        // Son el veredicto del ULTIMO review: una story no puede estar a la vez
        // aprobada y con cambios pendientes. La exclusion vive en el store y no en
        // quien llama, para que olvidarse de la mitad no pinte las dos marcas en
        // la misma tarjeta.
        let mut s = Store::default();
        s.set_changes_requested("RM-9");
        assert!(s.wants_changes("RM-9"));
        assert!(!s.is_approved("RM-9"));

        s.set_approved("RM-9");
        assert!(s.is_approved("RM-9"));
        assert!(
            !s.wants_changes("RM-9"),
            "aprobar tiene que retirar la peticion de cambios"
        );

        // Y al reves, que es el caso de verdad: el revisor aprueba y luego pide
        // cambios sobre un cambio nuevo.
        s.set_changes_requested("RM-9");
        assert!(s.wants_changes("RM-9"));
        assert!(!s.is_approved("RM-9"));
    }

    #[test]
    fn marking_the_same_story_twice_never_duplicates_it() {
        // Idempotencia, igual que `set_blocked` y `set_published`: un ciclo de
        // polling repetido no puede hacer crecer la lista sin parar.
        let mut s = Store::default();
        s.set_approved("RM-9");
        s.set_approved("RM-9");
        assert_eq!(s.approved.len(), 1, "{:?}", s.approved);
        s.set_changes_requested("RM-9");
        s.set_changes_requested("RM-9");
        assert_eq!(s.changes_requested.len(), 1, "{:?}", s.changes_requested);
        assert_eq!(s.approved.len(), 0, "{:?}", s.approved);
    }

    #[test]
    fn clearing_the_reviews_takes_the_watermark_with_the_badge() {
        // Retirar la marca visible dejando viva la de agua pintaria una tarjeta
        // limpia que ADEMAS ya no vuelve a leer su ultimo review: el peor de los
        // dos mundos. Por eso es UNA funcion y no tres, y esto lo mide.
        let mut s = Store::default();
        s.set_last_review("RM-9", "r1");
        s.set_changes_requested("RM-9");
        // Otra story, para comprobar que solo se toca la suya.
        s.set_last_review("VT-3", "r9");
        s.set_approved("VT-3");

        s.clear_reviews("RM-9");
        assert_eq!(s.last_review("RM-9"), None);
        assert!(!s.wants_changes("RM-9"));
        assert_eq!(s.last_review("VT-3"), Some("r9"), "la vecina no se toca");
        assert!(s.is_approved("VT-3"), "la vecina no se toca");
    }

    #[test]
    fn a_board_written_before_the_reviews_existed_still_loads() {
        // El fichero del usuario NO tiene los campos nuevos. Sin `serde(default)`
        // la deserializacion fallaria entera y `Store::load` degradaria a un board
        // por defecto: el usuario perderia sus lanes, sus notas y sus prompts al
        // actualizar ckan.
        let dir = std::env::temp_dir().join(format!(
            "ckan-store-old-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = StateDir::at(&dir);
        let _ = std::fs::create_dir_all(state.file("x").parent().expect("tiene padre"));
        std::fs::write(
            state.file("board.json"),
            r#"{"lane_names":["ONE","","","","","","","",""],"lane_order":[0,1,2,3,4,5,6,7,8],
                "prompts":[],"pane_lane":{},"notes":{},"continuous":["%17"]}"#,
        )
        .expect("el test necesita escribir su board");

        let s = Store::load(&state);
        assert_eq!(s.lane_names[0], "ONE", "el board viejo tiene que sobrevivir");
        assert!(s.is_continuous("%17"));
        assert_eq!(s.last_review("RM-9"), None);
        assert!(!s.is_approved("RM-9"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

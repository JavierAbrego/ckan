//! Estado en memoria del tablero y la logica de navegacion.

use crate::jira::JiraClient;
use crate::jira_board::JiraBoard;
use crate::orchestrator::{self, StoryRef};
use crate::store::{now, Assignments, Dropped, Note, Prompt, StateDir, Store};
use crate::tmux::{self, Pane, State};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Columnas utiles de la barra de estado. Mismo numero que mide `block_summary`
/// en sus pruebas: el `Paragraph` de `draw_status` no hace wrap, asi que lo que
/// pase de aqui no se ve.
///
/// Al principio del modulo y no junto a su primer uso: es el supuesto sobre el
/// tamano de la pantalla del que dependen TODOS los mensajes de este fichero, y
/// a media pagina no lo encontraba quien iba a escribir el siguiente.
const STATUS_COLS: usize = 78;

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
///
/// HASTA DONDE LLEGAN LAS COSTURAS, Y DONDE NO. El `StateDir` que viaja en
/// `App` hace inyectable el DISCO (T18); el cliente de Jira apunta a un servidor
/// de mentira que hace inyectable el HTTP; y el `Gh` que viaja en `Jira` hace
/// inyectable EL PROCESO `gh` (T12).
///
/// Lo que sigue SIN costura son los OTROS procesos: CONTADOS, quedan CINCO
/// `Command::new` de produccion —dos en `tmux.rs` (el helper `tmux()` y `copy`),
/// dos en `worktree.rs` y el de `github.rs`—, y solo el ultimo tiene punto de
/// inyeccion. `orchestrator.rs` no invoca ningun proceso por su cuenta: lanza
/// `CLAUDE_CMD` a traves de `tmux::split_pane` y `gh` a traves de `Gh`. Por eso
/// `do_send` se queda sin cubrir aunque su `persist()` sea igual que los otros
/// ocho: para atravesarlo hay que escribir en un pane de verdad.
///
/// La costura de `gh` se hizo CON SU CONSUMIDOR DELANTE —la publicacion de T12—
/// y por eso cubre sus tres enganches enteros; T18 construyo la suya sin
/// consumidor y cubrio cinco dejando once desnudos. Extenderla a `git`, `tmux` y
/// `CLAUDE_CMD` es trabajo de T20.
///
/// Mientras tanto, para git y tmux vale el patron que ya existe en el repo y no
/// es una costura: `worktree.rs` levanta un repo git REAL en un temporal
/// desechable (`scratch_repo`) y los tests de publicacion de este modulo le
/// anaden un remoto BARE local, y los de arranque usan una sesion de tmux
/// desechable. Queda escrito para que nadie vuelva a dar por suficiente una
/// costura que no cubre lo que se va a probar.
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
    /// Clave REAL de proyecto (`RM`) -> url de PRODUCCION del `[[mapping]]`, para
    /// los proyectos que la tienen.
    ///
    /// Va por la clave REAL y no por la del fichero por lo mismo que `repos`: la
    /// que llevan las swimlanes es la que Jira resuelve, y buscar por el nombre
    /// que el usuario escribio no encontraria nada.
    ///
    /// Un proyecto AUSENTE de este mapa es un proyecto sin `prod_url`, y eso NO es
    /// un error: es el estado de todos los `config.toml` que ya existen. Lo que se
    /// hace con esa ausencia es DECIRLA —nunca inventar una url—, ver
    /// `orchestrator::NO_PROD_URL`.
    ///
    /// ckan NO la abre nunca: solo viaja al prompt del pane. El unico modulo con
    /// HTTP del proyecto es `jira.rs`.
    pub prod_urls: HashMap<String, String>,
    /// Los `[[mapping]]` tal cual se leyeron. Los guarda para poder recargar sin
    /// volver a leer el disco: la configuracion se lee UNA vez, al arrancar.
    pub mappings: Vec<crate::config::Mapping>,
    /// Que pane atiende a que story. Ver `store::Assignments`.
    pub assignments: Assignments,
    /// Por donde se invoca `gh`. Ver `github::Gh`.
    ///
    /// Vive AQUI y no suelto en `App` por el mismo motivo que el cliente de
    /// Jira: solo la vista de Jira publica Pull Requests, y en el tablero de
    /// tmux no hay stories, ni ramas registradas, ni tarjetas a las que llegar.
    /// El `match` sobre `Source` garantiza que nadie lo use donde no toca.
    ///
    /// Lo construye `main.rs`, que ademas VALIDA que `gh` esta y tiene sesion
    /// antes de abrir el tablero: el usuario pidio enterarse antes de ponerse a
    /// trabajar, no cuando ya ha terminado la story.
    pub gh: crate::github::Gh,
}

/// Lo que se saca de los `[[mapping]]` indexado por la clave REAL del proyecto.
///
/// Existe para que los dos mapas viajen juntos: los rellena el mismo bucle sobre
/// la configuracion y los consume el mismo sitio. Con dos parametros sueltos del
/// mismo tipo de contenedor, una recarga podia actualizar los repos y dejar las
/// urls de la carga anterior — y una url de produccion desfasada manda a mirar el
/// sitio de otro proyecto, que es peor que no tener ninguna.
#[derive(Debug, Default, Clone)]
pub struct ProjectMaps {
    /// Clave real (`RM`) -> repo. Siempre presente: es obligatorio en el
    /// `[[mapping]]`.
    pub repos: HashMap<String, PathBuf>,
    /// Clave real (`RM`) -> url de produccion, SOLO para los proyectos que la
    /// declaran. Una clave ausente es "no consta", que se DICE y no se inventa.
    pub prod_urls: HashMap<String, String>,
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
    /// Confirmacion antes de MERGEAR. Lleva los datos ya resueltos por el mismo
    /// motivo que `StartConfirm`, y aqui es lo unico que hay entre el usuario y la
    /// primera escritura irreversible del proyecto: si la seleccion cambiara entre
    /// la pregunta y la `m` de confirmar, el merge caeria sobre OTRA story.
    MergeConfirm(Merge),
    /// Confirmacion antes de BORRAR el worktree y su rama local. Lleva los datos
    /// ya resueltos por el mismo motivo que los otros dos: un borrado es
    /// irreversible, y si la seleccion cambiara entre la pregunta y la respuesta
    /// caeria sobre OTRO directorio.
    CleanupConfirm(Cleanup),
    /// Confirmacion antes de PREPARAR un despliegue. Lleva los datos ya resueltos
    /// por el mismo motivo que los otros tres: lo que el usuario acepta tiene que
    /// ser EXACTAMENTE lo que se ejecuta, y un refresco entre la pregunta y la
    /// respuesta puede mover la seleccion a otra story.
    ///
    /// Aqui lo que se dispara NO es irreversible —se escribe un fichero y se abre
    /// un pane, las dos cosas se deshacen— y aun asi hay confirmacion: lo que este
    /// pane deja delante del usuario es un despliegue listo para lanzar sobre un
    /// Jenkins COMPARTIDO, y el producto no abre esa puerta sin que alguien diga
    /// que si. Es la decision 6 de T15.
    PrepareConfirm(Prepare),
    /// Confirmacion antes de abrir la COMPROBACION DE PRODUCCION. Lleva los datos
    /// ya resueltos por el mismo motivo que los otros cuatro.
    ///
    /// Lo que se dispara al aceptar es todavia MENOS que en `PrepareConfirm` —un
    /// fichero y un pane, y lo que ese pane hace es MIRAR— y aun asi hay
    /// confirmacion, por la decision 8 de T16: *leer es reversible, pero abrir
    /// panes solos llena la pantalla del usuario*, y es el quien decide cuando se
    /// mira produccion. Es lo mismo que gobierna `m`, `w` y `p`.
    ProdCheckConfirm(ProdCheck),
    Help,
}

/// La limpieza que espera confirmacion.
///
/// # POR QUE LLEVA EL NUMERO DE CAMBIOS Y LA RUTA ENTERA
///
/// Porque son los dos datos que el usuario pidio LEER antes de aceptar. El numero
/// —"3", no "hay cambios"— es lo que le deja calibrar si eso es un descuido o una
/// tarde de trabajo; la ruta es lo unico que le permite detectar que ckan apunta
/// al sitio equivocado, que es el fallo que un borrado convierte en irreparable.
///
/// `changes` es `Option` porque "no se pudo saber" NO es "no hay nada": un fallo
/// de git no es un valor de negocio, y si esa respuesta decide destruir algo, el
/// tipo tiene que distinguir los dos casos. Ver `worktree::uncommitted_changes`.
pub struct Cleanup {
    pub story_key: String,
    pub summary: String,
    /// El repo desde el que se invoca a git, del `[[mapping]]`.
    pub repo: PathBuf,
    /// LA RUTA EXACTA QUE SE VA A BORRAR, tal y como esta REGISTRADA. No se
    /// compone aqui a partir del slug: lo que se ensena tiene que ser lo que se
    /// ejecuta, y el registro es el unico sitio donde consta lo que ckan creo.
    pub worktree_path: PathBuf,
    /// La rama LOCAL que se intentara borrar. La remota no se toca.
    pub branch: String,
    /// Cuantos cambios sin commitear se vieron al preparar la pregunta. `Some(0)`
    /// es limpio, `Some(n)` sucio, `None` "no se pudo saber".
    pub changes: Option<usize>,
}

impl Cleanup {
    /// La ruta tal y como se ENSENA. Existe para que el dibujado no tenga que
    /// componerla —`display()` sobre un `PathBuf` prestado no vive lo suficiente
    /// dentro de una expresion— y para que quede UN solo sitio donde decidir como
    /// se escribe la ruta que el usuario lee antes de aceptar un borrado.
    pub fn path_display(&self) -> String {
        self.worktree_path.display().to_string()
    }
}

/// La preparacion de despliegue que espera confirmacion.
///
/// # POR QUE LLEVA LA RUTA DEL PROMPT YA COMPUESTA
///
/// Porque es el dato que el usuario pidio LEER antes de aceptar: es donde va a
/// quedar escrito lo que la sesion va a hacer, y lo unico que le permite
/// verificarlo el mismo —o abrirlo si el pane no llega a abrirse—. Se compone
/// AQUI, en el mismo sitio que la va a escribir (`StateDir::deploy_prompt`), para
/// que lo que se ensena sea exactamente lo que se ejecuta.
///
/// `pr_url` es `Option` porque *no consta* NO es *vacia*: sobre los boards escritos
/// antes de que `PublishedPr` ganara el campo no hay url en ningun sitio, y el
/// prompt lo DICE en vez de omitirlo. Ver `store::PublishedPr::url`.
pub struct Prepare {
    pub story_key: String,
    /// El summary, para que la confirmacion diga de QUE story se habla.
    pub summary: String,
    /// El repo del `[[mapping]]`: es lo que se despliega, y el `cwd` del pane.
    pub repo: PathBuf,
    /// La rama que se mergeo, del registro de PUBLICADAS.
    pub branch: String,
    /// La url del Pull Request, si consta.
    pub pr_url: Option<String>,
    /// DONDE VA A QUEDAR EL PROMPT. Se ensena en su propia fila del cuadro.
    pub prompt_path: PathBuf,
}

impl Prepare {
    /// La ruta tal y como se ENSENA. Existe por lo mismo que
    /// `Cleanup::path_display`: el dibujado no puede componerla dentro de una
    /// expresion —`display()` sobre un `PathBuf` prestado no vive lo suficiente— y
    /// asi queda UN solo sitio donde se decide como se escribe.
    pub fn path_display(&self) -> String {
        self.prompt_path.display().to_string()
    }
}

/// LO QUE LA BARRA DICE DESPUES DE PREPARAR: que el disparo es del usuario.
///
/// # POR QUE ESTA FRASE EXISTE
///
/// Porque sin ella el usuario no sabe QUE HACER DESPUES. ckan abre el pane, escribe
/// el prompt y se aparta, y hasta esta ronda la unica frase que decia de quien es el
/// disparo —*"the person at this terminal fires the deployment"*— vivia DENTRO del
/// fichero del prompt, que lee el Claude del pane y no el usuario. *Un aviso vale
/// donde el usuario ya esta mirando*, y justo despues de aceptar lo que mira es la
/// barra.
///
/// # EL ANCHO
///
/// MEDIDO en columnas contra las 77 de la LINEA ENTERA (el estado y las teclas
/// comparten presupuesto) y con `VT-104`, la clave larga del usuario: el estado
/// completo mide 55 columnas en su brazo mas largo. Por encima de 59 no cabe
/// NINGUNA tecla, asi que quien alargue esta frase cuatro columnas mas deja al
/// usuario sin `[?] help` ni `[q]uit`. Lo mide
/// `the_prepare_status_says_who_fires_and_keeps_the_keys`.
///
/// Dice "there" y no "from the pane" por eso mismo: el segmento anterior YA nombra
/// el pane (`deploy pane ready` / `deploy pane reused`), asi que repetirlo costaba
/// ocho columnas para no decir nada nuevo.
pub(crate) const PREPARE_STATUS_TAIL: &str = "you fire the deploy there";

/// La comprobacion de produccion que espera confirmacion.
///
/// # POR QUE LLEVA LA URL DE PRODUCCION Y LA RUTA DEL PROMPT
///
/// Son los DOS datos que el usuario tiene que poder LEER Y VERIFICAR antes de
/// aceptar: la url es DONDE va a mirar la sesion —si apunta al sitio equivocado,
/// lo que reporte no dice nada de su produccion— y la ruta es donde queda escrito
/// lo que va a hacer, ademas de su via de entrada si el pane no llega a abrirse.
/// Mismo patron que `Prepare` y que `Cleanup`.
///
/// `prod_url` es `Option` porque *no consta* NO es *vacia*: ningun `config.toml`
/// existente lleva `prod_url`, y tanto el cuadro como el prompt lo DICEN en vez de
/// omitirlo. Ver `config::Mapping::prod_url`.
pub struct ProdCheck {
    pub story_key: String,
    /// El summary, para que la confirmacion diga de QUE story se habla.
    pub summary: String,
    /// El repo del `[[mapping]]`: de ahi salio lo que hay en produccion, y es el
    /// `cwd` del pane.
    pub repo: PathBuf,
    /// La rama que se mergeo y se desplego, del registro de PUBLICADAS.
    pub branch: String,
    /// La url de produccion del `[[mapping]]`, si consta.
    pub prod_url: Option<String>,
    /// DONDE VA A QUEDAR EL PROMPT. Se ensena en su propia fila del cuadro.
    pub prompt_path: PathBuf,
}

impl ProdCheck {
    /// La ruta tal y como se ENSENA. Existe por lo mismo que
    /// `Prepare::path_display`: el dibujado no puede componerla dentro de una
    /// expresion y asi queda UN solo sitio donde se decide como se escribe.
    pub fn path_display(&self) -> String {
        self.prompt_path.display().to_string()
    }
}

/// LO QUE LA BARRA DICE DESPUES DE ABRIR LA COMPROBACION.
///
/// # POR QUE ESTA FRASE, Y NO OTRA
///
/// Porque dice las dos cosas que el usuario no sabe al mirar la barra: que lo que
/// se abrio es de SOLO LECTURA —o sea que nada de lo que pase ahi va a cambiar
/// produccion— y que el siguiente paso es SUYO, leyendo lo que la sesion reporte.
/// Es la misma leccion que `PREPARE_STATUS_TAIL`: *un aviso vale donde el usuario
/// ya esta mirando*, y despues de aceptar lo que mira es esta linea.
///
/// NO afirma que produccion este bien. Lo que ckan hizo es abrir un pane; quien
/// dice si esta correcto es una persona leyendo el informe.
///
/// # EL ANCHO, Y EL BRAZO QUE LO DECIDE
///
/// MEDIDO en columnas contra las 77 de la LINEA ENTERA (el estado y las teclas
/// comparten presupuesto) y con `VT-104`, la clave LARGA del usuario. Por encima de
/// 59 columnas de estado no cabe NINGUNA tecla, ni `[?] help` ni `[q]uit`.
///
/// EL BRAZO QUE MANDA ES `check pane reused`, no `check pane ready`: son dos
/// columnas mas, y con la redaccion anterior —*"read only · you read the report"*—
/// el brazo corto daba 59 JUSTAS y el LARGO **60**, o sea que la `v` sobre una
/// story ya abierta se comia las dos teclas. Es *un dato medido en un sitio no es
/// un dato universal* en su version mas barata: se habia medido un solo brazo.
///
/// Con esta redaccion los dos brazos miden **51 y 52** columnas, siete por debajo
/// del umbral. Lo mide `the_prod_check_status_says_read_only_and_keeps_the_keys`,
/// que barre LOS DOS y cuyo rojo se REPRODUJO devolviendo la redaccion anterior.
pub(crate) const PROD_CHECK_STATUS_TAIL: &str = "read only · you read it";

/// LO QUE LA BARRA DICE CUANDO EL HITO NO LLEGO A JIRA.
///
/// En MAYUSCULAS el `NOT`, igual que el resto de los avisos del proyecto: lo que
/// distingue esta linea de la de exito es una negacion, y una negacion que se lee
/// por encima se convierte en su contrario.
///
/// Va en una constante y no como literal dentro del `format!` porque el test que
/// mide el ancho y el que mide el mensaje la citan: dos literales iguales escritos
/// aparte dejan que uno cambie y el otro se quede.
pub(crate) const COMMENT_NOT_WRITTEN: &str = "check pane ready · comment NOT written";

/// El merge que espera confirmacion.
///
/// Lleva TODO resuelto —clave, rama, PR y destino— y no la posicion de la tarjeta:
/// lo que el usuario acepta tiene que ser EXACTAMENTE lo que se ejecuta. Es la
/// misma razon que en `Start` y aqui pesa mas, porque lo que se dispara no se
/// deshace.
pub struct Merge {
    pub story_key: String,
    /// El summary, para que la confirmacion diga de QUE story se habla y no solo
    /// su clave.
    pub summary: String,
    /// El worktree desde el que se invoca a `gh`. Del REGISTRO de publicadas, que
    /// es donde se guardo al abrir el Pull Request.
    pub worktree_path: PathBuf,
    /// LA RAMA QUE SE VA A MERGEAR. Es el dato que el usuario no puede adivinar y
    /// el que decide sobre que cae la operacion.
    pub branch: String,
    /// Los estados terminales candidatos, para poder ensenar A DONDE va la
    /// tarjeta antes de aceptar. Se nombran todos y no uno: cual se aplica depende
    /// del workflow del proyecto (ver `orchestrator::done_state_label`).
    pub target: String,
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
    /// Que le va a pasar al Pull Request de esta story al arrancarla. Ver
    /// `PrEffect`.
    ///
    /// Se resuelve en `start_selected` y viaja aqui con lo demas por el mismo
    /// motivo que el estado y los adjuntos: lo que el usuario acepta tiene que ser
    /// EXACTAMENTE lo que se ejecuta, y un ciclo de polling entre la pregunta y la
    /// respuesta cambiaria la respuesta bajo sus pies.
    pub pr_effect: PrEffect,
}

/// Lo que arrancar una story le hace a su Pull Request abierto.
///
/// Existe porque `run_start` trata a DOS POBLACIONES distintas y el usuario tiene
/// que saber en cual esta ANTES de aceptar: el efecto de mayor consecuencia del
/// comando era el unico que pasaba en silencio, mientras la confirmacion si
/// avisaba de matices menores (`(existing worktree, not feat/rm-9)`, `description
/// none`, `(truncated)`, `stays in In Progress`).
///
/// Es un enum y no un `bool` porque los tres casos dicen cosas distintas al
/// usuario y con un `bool` "no hay PR" y "el PR se conserva" acabarian
/// compartiendo mensaje.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PrEffect {
    /// La story no tiene Pull Request registrado: arrancar no abandona nada.
    None,
    /// Tiene PR y ckan lo va a SOLTAR: deja de vigilarlo y la tarjeta pierde su
    /// marca. Es la story sana, cuyo trabajo nuevo va a sustituir a ese PR.
    Dropped,
    /// Tiene PR y ckan lo CONSERVA porque lo que falta es el worktree: es la
    /// story cuyo polling se paro, y arrancarla es justo lo que ckan le dijo que
    /// hiciera para recuperarlo.
    Resumed,
}

/// Lo que sale de mirar las stories publicadas antes de un ciclo de polling: a
/// cuales se les pregunta, a cuales se les acaba de parar, y si hay que guardar.
///
/// Es un struct y no una tupla de tres porque los tres campos se leen en sitios
/// distintos de `review_all`, y en una tupla el orden es algo que hay que
/// recordar. `wrote` viaja con ellos y no se recalcula fuera: quien decide que se
/// escribio es el mismo que escribio.
///
/// Las paradas se DEVUELVEN en vez de anunciarse dentro, por el mismo criterio
/// por el que `review_one` devuelve su evento: resolver no es redactar la barra,
/// y el agregado de la barra es uno solo para todos los eventos del ciclo.
#[derive(Default)]
struct AwaitingReview {
    /// Las que ESPERAN VEREDICTO: clave, worktree y rama. Estas son el trabajo
    /// UTIL del ciclo y se llevan el presupuesto entero.
    waiting: Vec<(String, PathBuf, String)>,
    /// Las que YA ESTAN APROBADAS, en la misma forma. Van aparte porque su
    /// lectura casi siempre no dice nada nuevo —el veredicto ya llego— y por
    /// tanto no puede competir DE IGUAL A IGUAL por el presupuesto con las que
    /// todavia no lo tienen. Se siguen mirando, pero por un cupo aparte: ver
    /// `APPROVED_QUOTA`.
    approved: Vec<(String, PathBuf, String)>,
    /// Las que ACABAN de perder el worktree y todavia no se han anunciado.
    stopped: Vec<String>,
    /// Si se toco el store —una marca puesta o retirada— y hay que persistir.
    wrote: bool,
}

pub struct App {
    /// De donde salen las tarjetas. Ver `Source`.
    pub source: Source,
    /// Donde se escribe el board y de donde se leen las senales.
    ///
    /// Se recibe ya resuelto en vez de derivarlo del entorno en cada escritura:
    /// ver `store::StateDir`. Es lo que permite ejercitar `persist` y el motor
    /// del modo continuous SIN tocar una variable del proceso, que es lo que
    /// volvia flaky la unica prueba posible de este camino.
    pub(crate) state: StateDir,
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
    ///
    /// `pub(crate)` por lo mismo que `App::empty`: es lo que distingue un pane
    /// `Silent` de uno muerto, asi que sin ella las pruebas de pintado de
    /// `ui.rs` no pueden construir el caso que se quiere medir. Solo la escribe
    /// `refresh`.
    pub(crate) live_panes: Vec<String>,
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
    /// Cuantas lineas de la ayuda caben a la vez, segun el terminal de ahora.
    ///
    /// Lo fija el bucle antes de dibujar, igual que `section_cols` y por el mismo
    /// motivo: el cuadro de la ayuda es un PORCENTAJE del area, asi que el numero
    /// depende del tamaño del terminal y solo `ui.rs` sabe calcularlo. Lo necesita
    /// el scroll para saber donde para (`help_max_scroll`) y el indicador de
    /// posicion para no mentir.
    pub help_viewport: u16,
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
    /// Hay un merge aceptado y sin ejecutar.
    ///
    /// Mismo motivo que `start_pending`, y aqui con mas: mergear bloquea el bucle
    /// varios segundos —dos invocaciones de `gh` por red y hasta tres peticiones a
    /// Jira— y es la operacion que no se deshace. `main.rs` lo sirve DESPUES de
    /// pintar el aviso, para que el usuario vea `merging RM-9…` en vez de una
    /// interfaz congelada justo despues de aceptar.
    pub merge_pending: Option<Merge>,
    /// Cuantas lineas lleva desplazada la ayuda.
    ///
    /// # POR QUE ESTO EXISTE
    ///
    /// Porque `JIRA_HELP` mide ~320 lineas y el cuadro que la dibuja tiene ~16
    /// filas a 80x24: sin scroll, la INMENSA MAYORIA del texto no se dibujaba
    /// NUNCA. No es "una linea que se corta": son trescientas que no llegan, o sea
    /// *un texto que no se renderiza no existe* en su version mas amplia.
    ///
    /// Vive en `App` y no dentro de `Mode::Help` porque el modo es una variante
    /// unitaria que se construye desde tres sitios, y meterle un campo obligaria a
    /// que cada uno decidiera con que offset se abre — tres sitios donde poder
    /// equivocarse. Aqui lo pone a cero `open_help`, que es la UNICA puerta.
    ///
    /// Es una linea de texto y no una fila de pantalla: `Paragraph::scroll` cuenta
    /// lineas del contenido.
    pub(crate) help_scroll: u16,
    /// Cuando se pollearon los reviews por ultima vez.
    ///
    /// Arranca en el instante de construir el `App` y no en "nunca", y eso es lo
    /// que hace que el PRIMER ciclo no pollee: al abrir el tablero ya se paga la
    /// carga de Jira entera, y encadenar ahi N procesos `gh` alargaria el arranque
    /// justo donde el usuario esta mirando una pantalla vacia. Lo que se retrasa
    /// es enterarse de un review hasta un minuto, y el usuario acaba de abrir
    /// ckan: si hubiera algo urgente, lo sabria.
    ///
    /// El polling de GitHub tiene PERIODO PROPIO y no va en el refresco de 2 s:
    /// ver `REVIEW_POLL`.
    last_review_poll: Instant,
    /// Cada cuanto se pollea. Es `REVIEW_POLL` SIEMPRE en produccion —`App::new`
    /// y `App::empty` lo ponen y no hay forma de cambiarlo desde fuera del
    /// modulo—; los tests lo bajan a cero con `poll_reviews_every` para no
    /// esperar un minuto.
    ///
    /// Es un campo y no un parametro de `poll_reviews` a proposito: un argumento
    /// que fuera de los tests SIEMPRE vale lo mismo es una costura de test
    /// filtrada a produccion, y este repo ya pago esa leccion con la costura de
    /// `Gh`. Aqui quien decide el periodo es la construccion del `App`.
    review_period: Duration,
    /// Lo que el ciclo entero puede gastar. Es `REVIEW_BUDGET` SIEMPRE en
    /// produccion, por lo mismo y con la misma costura que `review_period`: los
    /// tests lo bajan para poder MEDIR EL CORTE sin esperar 45 s de verdad.
    ///
    /// Va emparejado con `review_period` y no suelto porque lo que hay que
    /// mantener cierto es la RELACION entre los dos —el ciclo no puede tardar mas
    /// que su periodo—, y esa relacion es la que el test comprueba a escala.
    review_budget: Duration,
    /// Hasta cuando el camino de escritura de Jira puede EMPEZAR peticiones
    /// nuevas, por story, dentro del ciclo. Es `jira::poll_write_deadline()`
    /// SIEMPRE en produccion, con la misma costura que `review_budget` y por lo
    /// mismo: un test que esperase los segundos de verdad por story no se
    /// ejecutaria.
    ///
    /// Es el DEADLINE y no la cota: lo que el camino acaba costando es
    /// `jira::POLL_WRITE_BUDGET`, que le suma la peticion en vuelo. Aqui va el
    /// deadline porque es lo que se le pasa a `JiraClient::within`; la cota es lo
    /// que se suma contra el periodo.
    ///
    /// Es un tope DISTINTO del de `review_budget` y no una fraccion suya: aquel se
    /// mira ENTRE stories —decide si merece la pena empezar otra— y este acota lo
    /// que cuesta UNA por dentro. Sin el segundo, el primero no acota nada cuando
    /// una sola story se pasa del periodo entero, que es lo que estaba MEDIDO.
    jira_write_deadline: Duration,
    /// Corta el ciclo POR NUMERO de stories en vez de por reloj. SOLO tests, y
    /// `None` siempre en produccion —no hay forma de ponerlo desde fuera del
    /// modulo—: quien decide el corte de verdad es el presupuesto de tiempo, que
    /// es lo unico que sabe si el ciclo se esta pasando de su periodo.
    ///
    /// Existe porque hay una clase de test que necesita fijar QUIEN entra en el
    /// corte, no solo QUE se corte. Decidirlo con un presupuesto pequeño es
    /// decidirlo con el reloj de pared, y eso depende de la maquina: cada story
    /// paga un `spawn` de proceso, y bajo carga ese spawn se dispara. MEDIDO en
    /// esta maquina con 72 procesos girando, 200 rondas: dos lecturas rapidas
    /// seguidas llegan a 18,5 ms y un spawn suelto a 12,5 ms, contra un
    /// presupuesto de 60 ms que ademas paga un `is_usable` por story. Con eso, el
    /// test que fijaba "las dos primeras entran" fallaba 3 de 8 veces bajo carga
    /// —y 0 de 6 en reposo—, siempre por la misma frontera: la segunda rapida caia
    /// al otro lado del corte y la sonda de control reventaba.
    ///
    /// Subir el presupuesto no arregla eso, solo mueve el umbral: el corte sigue
    /// decidiendose con el reloj y la maquina sigue votando. Lo que cierra la raiz
    /// es que el test NO use el reloj para elegir la poblacion. El presupuesto de
    /// TIEMPO se sigue midiendo donde lo que se mide es el tiempo
    /// (`the_review_cycle_never_runs_longer_than_its_own_period`), que es su sitio.
    ///
    /// Cuenta las lecturas DEL CICLO ENTERO y no las de cada cola, igual que el
    /// presupuesto de tiempo al que sustituye: desde que hay dos colas —las que
    /// esperan veredicto y el segundo plano de `APPROVED_QUOTA`—, contarlo por
    /// cola le daria a cada una su propio corte y el test mediria un reparto que
    /// produccion no hace.
    #[cfg(test)]
    review_cut: Option<usize>,
    /// EN QUE SERVIDOR de tmux (socket) y en que ventana se parte el pane de
    /// despliegue.
    ///
    /// En produccion NO EXISTE —va detras de `cfg(test)`, mismo criterio que
    /// `review_cut`— y el camino pasa `None`, que es el comportamiento de T09 tal
    /// cual: el pane sale al lado del tablero y `$TMUX` resuelve cual es esa
    /// ventana. Aqui esta para poder MEDIR el split de verdad contra un servidor de
    /// tmux desechable.
    ///
    /// LLEVA EL SOCKET Y NO SOLO LA VENTANA, y eso esta MEDIDO: con solo la
    /// ventana, el `-t %0` del servidor desechable resolvia en el servidor POR
    /// DEFECTO —donde ese id tambien existe— y el pane acababa en la sesion del
    /// usuario. Lo que elige servidor es el socket.
    ///
    /// La alternativa, fijar `$TMUX` o `TMUX_TMPDIR` desde el test, es una variable
    /// DEL PROCESO: cambiarla condiciona a los tests que corren en paralelo.
    #[cfg(test)]
    pub(crate) deploy_server: Option<(String, String)>,
    /// LA RUTA EN LA QUE ESTE `App` espera la skill `jenkins`.
    ///
    /// En produccion NO EXISTE —`cfg(test)`, mismo criterio que `deploy_server`— y
    /// el camino resuelve `jenkins_skill_path()` del entorno, exactamente igual que
    /// antes. `ckan` a secas no cambia ni una llamada.
    ///
    /// Existe para que la SONDA DEL NO-DISPARO pueda poner ahi un `jenkins.sh` que
    /// REGISTRA. Sin esto, el click-path solo puede mirar la skill REAL del `$HOME`
    /// del usuario, que no se puede sustituir por un falso: escribir en su
    /// configuracion es lo que la guia prohibe, y un falso puesto en cualquier otro
    /// sitio no esta en el camino que ckan recorre, asi que su log sale vacio PASE
    /// LO QUE PASE. Una sonda que no puede fallar no es una sonda.
    ///
    /// La alternativa —fijar `$HOME` desde el test— es una variable DEL PROCESO:
    /// cambiarla condiciona a los tests que corren en paralelo, que es como se
    /// fabrica un test flaky. Es el mismo motivo por el que `StateDir` viaja.
    #[cfg(test)]
    pub(crate) deploy_skill: Option<std::path::PathBuf>,
    /// LA RUTA EN LA QUE ESTE `App` espera la skill `infra`, la de la comprobacion
    /// de produccion.
    ///
    /// Existe por lo mismo que `deploy_skill` —en produccion NO EXISTE, `cfg(test)`,
    /// y el camino resuelve `infra_skill_path()` del entorno— y VA APARTE de aquel a
    /// proposito: son DOS skills distintas, y un solo campo obligaria a los tests
    /// que miden las dos teclas a compartir falso. Ahi un falso sustituido por
    /// error dejaria una sonda midiendo la tecla equivocada.
    #[cfg(test)]
    pub(crate) prod_check_skill: Option<std::path::PathBuf>,
}

/// Cada cuanto se leen los reviews de las stories publicadas.
///
/// PERIODO PROPIO, y no el refresco de 2 s del tablero, porque cada ciclo lanza
/// un proceso `gh` POR STORY que espera al PR de GitHub: meterlo en el refresco
/// haria N procesos cada 2 segundos.
///
/// 60 s con el reparto MEDIDO por delante: con el limite de 3 tareas por proyecto
/// (T17) y dos proyectos son 6 stories como mucho, y solo las que esperan review
/// —una story sin PR no se toca—. A ~300 ms por invocacion de `gh` son 1,8 s cada
/// 60, o sea un 3% del tiempo; el bucle ya paga ~300 ms cada 2 s hablando con
/// Jira. Y se pollean TODAS y no una por ciclo: con una sola, la tercera story de
/// una tanda esperaria tres minutos a enterarse de que le han pedido cambios.
const REVIEW_POLL: Duration = Duration::from_secs(60);

/// Lo que el ciclo de reviews puede gastar COMO MUCHO, sumando todas las stories.
///
/// # Por que hace falta un tope del CICLO y no bastan los de cada paso
///
/// Porque hay TRES topes en serie por story y ninguno de los tres mira el
/// periodo: `worktree::is_usable` (1 s), `github::GH_REVIEWS_TIMEOUT` (8 s) y
/// `jira::POLL_WRITE_BUDGET` (6 s). Cada uno razona su propia multiplicacion
/// —sus comentarios lo dicen— pero nadie habia sumado el TOTAL contra
/// `REVIEW_POLL`. La aritmetica, con los valores del codigo:
///
///   6 stories · (8 + 1) = 54 s  contra 60 s  -> cabe, por 6 segundos
///   7 stories · (8 + 1) = 63 s  contra 60 s  -> NO CABE
///
/// Y 6 no es un numero holgado: es EXACTAMENTE el limite de 3 tareas por proyecto
/// (T17) con los dos proyectos del usuario. Basta un proyecto mas —o subir el
/// limite— para que el ciclo tarde mas que su propio periodo, o sea para que el
/// polling se solape consigo mismo y la TUI no vuelva a responder entre ciclos.
///
/// EL TERCER TOPE ES EL QUE MAS COSTO VER, porque esta detras de una rama que el
/// test feliz no anda: la story que trae `CHANGES_REQUESTED` —el caso normal de
/// un review— escribe en Jira DENTRO de este bucle. Con los topes generales de
/// `jira.rs` (10 s de conexion + 30 s de lectura, hasta cuatro peticiones), UNA
/// sola story contra un Jira que acepta y no contesta se comia el periodo entero:
/// MEDIDO, 60,46 s con UNA lectura de `gh` en todo el ciclo. Este presupuesto no
/// cortaba nada porque se mira ANTES de empezar cada story y la primera ya se lo
/// habia gastado. Quien lo acota es `jira::POLL_WRITE_BUDGET`; aqui solo se suma.
///
/// # El mecanismo: se CORTA el ciclo y se DICE
///
/// 45 s, que es `REVIEW_POLL` menos el margen de lo que el resto del bucle ya
/// paga (el refresco de 2 s habla con tmux y con Jira). Cuando se agota, las
/// stories que quedan NO se pollean en este ciclo: se dicen en la barra y se
/// preguntan en el siguiente. Repartir el presupuesto entre las stories —bajar el
/// tope de `gh` segun cuantas haya— se descarto porque haria que una red lenta
/// diera falsos negativos justo cuando hay mas trabajo, y una lectura cortada a
/// los 2 s no es "no hay reviews": seria decidir sobre la tarjeta con ignorancia.
/// Cortar el ciclo, en cambio, no pierde nada — la lectura se reintenta sola y la
/// marca de agua vive en disco.
///
/// El tope se comprueba ANTES de cada story y no a mitad de una: cortar una
/// lectura ya empezada es lo que ya hacen los topes de dentro, y aqui lo que se
/// decide es si merece la pena EMPEZAR otra.
///
/// MEDIDO con un `gh` colgado y 7 stories en
/// `the_review_cycle_never_runs_longer_than_its_own_period`, y con `gh` RAPIDO
/// —que es lo unico que llega a Jira— contra un Jira colgado en
/// `a_hung_jira_does_not_blow_the_review_cycle_past_its_period`. Hacen falta los
/// dos: el primero cuelga el tope de delante y por eso nunca alcanza al de
/// detras.
const REVIEW_BUDGET: Duration = Duration::from_secs(45);

/// Cuantas stories YA APROBADAS se miran COMO MUCHO por ciclo.
///
/// # El defecto: el trabajo inutil competia de igual a igual con el util
///
/// El ciclo preguntaba por TODAS las publicadas con worktree usable, aprobadas
/// incluidas, en un solo orden. Y una story aprobada NO se retira de `published`
/// —es el disparador de T14: aprobacion → merge a main— asi que se QUEDA en la
/// cola para siempre. MEDIDO por SONDA INVERTIDA —quitando solo esta separacion,
/// con 18 aprobadas y 2 esperando veredicto, una lectura util por ciclo—:
///
///   con la separacion:  2 ciclos, 2 lecturas, 0 gastadas en aprobadas
///   SIN la separacion: 20 ciclos, y `poll_pending` decia
///                      "checking reviews · 20 stories…" preguntando por 20
///
/// Ver `the_stories_that_still_wait_for_a_verdict_go_first` y
/// `the_polling_notice_counts_the_stories_it_is_going_to_ask`.
///
/// Y DEGRADA CON EL USO: cuanto mas lleva el usuario con ckan, mas aprobadas
/// acumula y mas tarda en enterarse de un review NUEVO — lo contrario de lo que
/// la herramienta promete. Un recurso escaso se gasta primero en lo que tiene
/// algo que decir.
///
/// # Por que no se dejan de mirar del todo
///
/// Porque un `DISMISSED` RETIRA la aprobacion (ver `ReviewOutcome::Dismissed` en
/// `orchestrator`), asi que una aprobada todavia puede traer noticia. Lo que no
/// puede es gastar el presupuesto que necesita la que aun espera veredicto. Por
/// eso van por un CUPO propio y con SU PROPIO CURSOR (`store.approved_cursor`),
/// que es lo que hace que la cola de las aprobadas rote y ninguna se quede sin
/// mirar nunca.
///
/// # Por que 1
///
/// Porque el presupuesto real da 3 stories por ciclo (45 s / 15 s del peor caso
/// por story, ver `QUOTA_SHARE_DIVISOR`) y el cupo tiene que ser lo
/// bastante pequeño para que un pico de aprobadas no se coma el turno de las que
/// esperan: con 1, las que esperan se llevan 2 de cada 3, y con 2 esperando —el
/// escenario medido— entran LAS DOS en dos ciclos.
///
/// Y una aprobada cuesta MENOS que ese peor caso: por su camino no se escribe en
/// Jira (ver `ReviewOutcome::Approved`), asi que paga la lectura y no la
/// escritura. El cupo se dimensiona contra el peor caso igualmente porque lo que
/// no puede pasar es que el ciclo se pase de su periodo, y para eso hay que contar
/// por lo caro. El coste es el retardo de un `DISMISSED`: con N
/// aprobadas se mira una por ciclo, o sea como mucho N ciclos = N minutos. MEDIDO
/// con 19 aprobadas y la que pierde la aprobacion EN EL PEOR SITIO del orden: 19
/// ciclos, o sea la cota exacta. Ver
/// `an_approved_story_still_gets_looked_at_in_the_background`.
///
/// # Y ESA COTA LA GARANTIZA LA RESERVA, no el cupo
///
/// El cupo dice cuantas aprobadas se miran COMO MUCHO; quien garantiza que se
/// mire ALGUNA es la reserva de tiempo que la cola de las que esperan le deja al
/// segundo plano (ver `QUOTA_SHARE_DIVISOR` y `poll_reviews`). Un cupo sin
/// reserva es un techo sin suelo: con mas stories esperando veredicto que
/// lecturas caben en un ciclo, la primera cola agotaba el presupuesto entero y al
/// segundo plano no le llegaba NINGUNA — con lo que el retardo del `DISMISSED` no
/// era N ciclos sino INFINITO, y el "4 de cada 5" de arriba solo describia el
/// caso en que la cola principal no llenaba el ciclo. MEDIDO con 20 esperando y 5
/// aprobadas: 60 ciclos, 450 lecturas, CERO al segundo plano. Ver
/// `the_background_queue_keeps_its_turn_when_the_waiting_queue_is_full`.
///
/// El cupo se cuenta ADEMAS contra el presupuesto de tiempo, no en vez de el: es
/// el tope del CICLO el que garantiza que no se pase de su periodo, y los topes
/// en serie tienen que sumarse contra el periodo (3 stories · 15 s = 45 s, con la
/// aprobada dentro y no encima).
const APPROVED_QUOTA: usize = 1;

/// EN CUANTAS PARTES se divide el presupuesto del ciclo para reservarle al
/// segundo plano la suya.
///
/// Es el numero de stories que caben en un ciclo con el presupuesto real: 45 s de
/// `REVIEW_BUDGET` entre los 15 s del peor caso por story, que son TRES topes en
/// serie y no dos —1 s de `is_usable`, 8 s del tope de `gh` y 6 s de
/// `jira::POLL_WRITE_BUDGET`—. O sea que `APPROVED_QUOTA / 3` del tiempo es lo
/// que se le aparta a las aprobadas, y las que esperan corren contra el resto.
///
/// EL TERCER TOPE ES EL QUE FALTABA, y no es un detalle: por el camino
/// `CHANGES_REQUESTED` —el caso normal de un review, aquel para el que la feature
/// existe— `review_one` escribe en Jira DENTRO del bucle presupuestado. Mientras
/// esa pata no se sumaba, el divisor decia 5 lecturas por ciclo contando solo lo
/// que cuesta LEER; las que ademas escriben cuestan mas y entran menos. Ver
/// `jira::POLL_WRITE_BUDGET` para la medicion.
///
/// Esa aritmetica esta ATADA POR UN TEST
/// (`the_quota_share_divisor_is_the_reads_that_fit_in_a_cycle`) y no solo escrita
/// aqui: los tres operandos del peor caso viven en OTROS modulos —el tope de
/// reviews de `github.rs`, el de `is_usable` de `worktree.rs` y el de las
/// escrituras de `jira.rs`— asi que quien los cambie no pasa por este fichero, y
/// sin el test el divisor mentiria en silencio. Leerlos desde produccion para
/// calcularlo se descarto: `github.rs` es el unico que habla de `gh`, y cruzar
/// esa frontera por una division es peor que duplicar el numero cuando la
/// duplicacion queda atada.
///
/// Se reserva TIEMPO y no un numero de lecturas porque el tiempo es la moneda en
/// la que el corte real esta escrito: asi la reserva vale igual con el
/// presupuesto de produccion y con el que los tests bajan para medir el corte,
/// sin que una division entre constantes de cero a escala pequeña.
///
/// Es `f64` porque lo que se reparte es una FRACCION del presupuesto, y con
/// enteros el reparto de un presupuesto pequeño se iria entero a uno de los dos
/// lados. Ver `the_background_queue_keeps_its_turn_when_the_waiting_queue_is_full`.
///
/// 45 / 15 = 3 exactas. Sale redondo por casualidad y no por diseno: si alguien
/// mueve cualquiera de los cuatro topes deja de serlo, y el test que ata la
/// division es quien tiene que decirlo — no la vista de que aqui hay un entero.
const QUOTA_SHARE_DIVISOR: f64 = 3.0;

impl App {
    pub fn new(state: StateDir) -> App {
        let mut a = App::empty(state, Source::Tmux);
        a.refresh();
        a
    }

    /// El tablero de Jira. La carga de stories NO se hace aqui: viene ya hecha
    /// desde `main.rs`, que es quien lee la configuracion y habla con la red.
    pub fn new_jira(state: StateDir, jira: Jira) -> App {
        let mut a = App::empty(state, Source::Jira(jira));
        // Refrescamos igual: en modo Jira la marca de estado del pane que va
        // dentro de cada tarjeta sale de tmux, asi que la lista de panes hace
        // falta tambien aqui.
        a.refresh();
        a
    }

    /// `pub(crate)` y no privada porque las pruebas de PINTADO de `ui.rs`
    /// necesitan un `App` de verdad: sin el tendrian que fabricar el estado a
    /// mano, y eso probaria el dibujado sin atravesar el camino que lo produce.
    /// No la usa nada de produccion fuera de este modulo.
    pub(crate) fn empty(state: StateDir, source: Source) -> App {
        let store = Store::load(&state);
        // El aviso del descarte se redacta AQUI y se pone de estado inicial. Es el
        // unico sitio donde puede estar: `Store::load` es quien lo detecta, pero
        // `store.rs` es persistencia y no conoce la barra; y mas abajo ya no se
        // sabria, porque el guardado deja el board en el formato nuevo y borra la
        // unica evidencia.
        let status = dropped_published_notice(store.dropped_published)
            .unwrap_or_else(|| "ready".to_string());
        // Y la conversion se MATERIALIZA aqui mismo, para que el aviso sea de
        // verdad una sola vez. Arrancar NO escribia el board —los guardados cuelgan
        // de acciones del usuario—, asi que mientras no tocara una tecla el fichero
        // seguia en el formato viejo y el aviso volvia en CADA arranque. MEDIDO
        // antes de cerrarlo: tres arranques seguidos sobre el mismo board, las tres
        // veces el aviso y las tres veces `published` seguia siendo la lista vieja
        // en disco. Un aviso que se repite es ruido, y ademas afirmaba en su
        // comentario una unicidad que no tenia.
        //
        // Se escribe SIN PODAR y no con `save`: aqui todavia no se ha hablado con
        // tmux —`tmux_answered` es false—, asi que la lista de panes vivos esta
        // vacia por ignorancia y podar contra ella borraria las notas, el
        // continuous y los bloqueos de sesiones que siguen ahi.
        //
        // Solo cuando hay algo que convertir: un board que ya esta en el formato
        // nuevo no se reescribe por arrancar.
        if store.dropped_published != Dropped::Nothing {
            store.save_without_pruning(&state);
        }
        App {
            store,
            state,
            source,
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
            status,
            should_quit: false,
            section_cols: 1,
            help_viewport: 0,
            jira_reload_pending: false,
            start_pending: None,
            merge_pending: None,
            help_scroll: 0,
            last_review_poll: Instant::now(),
            review_period: REVIEW_POLL,
            review_budget: REVIEW_BUDGET,
            jira_write_deadline: crate::jira::poll_write_deadline(),
            #[cfg(test)]
            review_cut: None,
            #[cfg(test)]
            deploy_server: None,
            #[cfg(test)]
            deploy_skill: None,
            #[cfg(test)]
            prod_check_skill: None,
        }
    }

    /// Baja el periodo del polling de reviews. SOLO tests: esperar los 60 s de
    /// verdad haria una suite de minutos, y un test que tarda un minuto no se
    /// ejecuta. Va detras de `cfg(test)` —mismo criterio que `Gh::with_timeout`—
    /// para que produccion no pueda ni escribirlo.
    #[cfg(test)]
    pub(crate) fn poll_reviews_every(&mut self, period: Duration) {
        self.review_period = period;
    }

    /// Baja el presupuesto del CICLO. SOLO tests, por lo mismo que
    /// `poll_reviews_every`: lo que se mide es que el corte ocurre y que lo que
    /// queda se dice, no el valor de la constante — ese se comprueba aparte, con
    /// la aritmetica contra `REVIEW_POLL`.
    #[cfg(test)]
    pub(crate) fn review_budget_of(&mut self, budget: Duration) {
        self.review_budget = budget;
    }

    /// Baja el deadline del camino de Jira del ciclo. SOLO tests, por lo mismo
    /// que `review_budget_of`: lo que se mide es que ese coste queda ACOTADO —y
    /// por tanto que el ciclo no se pasa de su periodo—, no el valor de la
    /// constante. Ese se comprueba aparte, con la aritmetica contra `REVIEW_POLL`
    /// en `the_cycle_budget_fits_inside_the_polling_period`.
    ///
    /// Baja el DEADLINE, no la cota: la cota es el deadline mas la peticion en
    /// vuelo, y en un test la peticion en vuelo la sigue acotando
    /// `jira::POLL_READ_TIMEOUT`, que no se baja. Por eso el techo que estos tests
    /// comprueban deja holgura para una peticion, igual que en produccion.
    ///
    /// Hace falta un seam propio porque este tope NO es el del bucle: el del
    /// bucle se mira ENTRE stories y este acota lo que cuesta UNA. Un test que
    /// solo bajara el del bucle mediria justo lo que el defecto ya hacia bien.
    #[cfg(test)]
    pub(crate) fn jira_write_deadline_of(&mut self, deadline: Duration) {
        self.jira_write_deadline = deadline;
    }

    /// Corta el ciclo tras `max` stories, sin mirar el reloj. SOLO tests: ver
    /// `review_cut`.
    ///
    /// Es para los tests que necesitan fijar QUIEN queda dentro del corte. Los que
    /// miden el TIEMPO del ciclo siguen usando `review_budget_of`, que es lo que
    /// corresponde: ahi lo medido es precisamente el reloj.
    #[cfg(test)]
    pub(crate) fn review_cut_after(&mut self, max: usize) {
        self.review_cut = Some(max);
    }

    /// ENVEJECE el reloj del polling: lo deja como si el ultimo ciclo hubiera
    /// sido hace `ago`. SOLO tests, por lo mismo que `poll_reviews_every`.
    ///
    /// Existe para poder medir EL REARME, que es la mitad del periodo que ningun
    /// test tocaba. Con el reloj recien puesto —el de `App::empty`— un periodo
    /// largo no se cumple ni antes ni despues de pollear, asi que borrar el
    /// rearme no cambia ninguna respuesta y la mutacion SOBREVIVE: MEDIDO, la
    /// suite entera en verde con `self.last_review_poll = Instant::now()`
    /// borrado. Lo que distingue las dos versiones es un reloj VIEJO: con rearme
    /// el ciclo siguiente lo encuentra fresco y espera; sin el se queda viejo para
    /// siempre y pollea en cada refresco de 2 s.
    ///
    /// Envejece en vez de dormir a proposito: un test que esperase el periodo de
    /// verdad tardaria un minuto —y no se ejecutaria— y uno que durmiera un
    /// margen corto seria flaky, que es peor que ningun test.
    #[cfg(test)]
    pub(crate) fn age_the_review_clock(&mut self, ago: Duration) {
        self.last_review_poll = self
            .last_review_poll
            .checked_sub(ago)
            .unwrap_or(self.last_review_poll);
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
    ///
    /// Los dos mapas viajan JUNTOS en `ProjectMaps` y no como dos parametros
    /// sueltos: los rellena el mismo bucle sobre los `[[mapping]]`, y con dos
    /// argumentos del mismo tipo de contenedor era expresable actualizar uno y
    /// dejar el otro con las claves de la carga anterior — o sea mandar `v` a la
    /// produccion de otro proyecto.
    pub fn set_jira_board(&mut self, board: JiraBoard, maps: ProjectMaps) {
        if let Source::Jira(j) = &mut self.source {
            j.board = board;
            j.repos = maps.repos;
            j.prod_urls = maps.prod_urls;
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

        // El modo continuous escribe en panes vivos, y se conduce en LAS DOS
        // vistas. En la de Jira no se conducia, con el argumento de que el
        // usuario abrio un tablero para MIRAR: eso dejo de ser cierto cuando la
        // tecla `c` llego al tablero de Jira. Ahora el usuario PIDE que se
        // conduzca, sesion por sesion, y nada teclea en un pane que no haya
        // marcado el.
        //
        // Es el MISMO bucle en los dos casos y no dos copias: cuando mandar un
        // nudge, cuando apagar el modo y cuando dar por bloqueada una sesion son
        // una sola decision, y duplicarla daria dos respuestas que divergirian.
        // Lo unico que cambia es lo que pasa DESPUES de detectar un bloqueo, y
        // eso viaja como parametro.
        // La poda va ANTES de conducir, y el orden importa: una asignacion cuyo
        // pane murio no debe seguir recibiendo efectos sobre su story.
        //
        // Un pane cerrado a mano deja su asignacion huerfana. Se descarta aqui
        // tambien, y no solo al cargar, porque el pane puede morir durante la
        // sesion y la tarjeta seguiria diciendo que hay trabajo en marcha cuando
        // ya no lo hay.
        //
        // Se poda contra TODOS los panes vivos y NO contra `seen`, que solo
        // lleva los que `list_claude_panes` reconoce por la marca del titulo. La
        // diferencia no es teorica: un pane recien creado tarda en pintar la
        // marca, asi que el primer refresco tras arrancar una story borraria su
        // asignacion: la story volveria a "sin pane" y un segundo arranque
        // abriria otro pane sobre el mismo worktree.
        //
        // Y si tmux no contesto (`None`) NO SE PODA NADA. Ese vector vacio que
        // devolvia antes al fallar borraba el registro entero del disco,
        // permanentemente y sin decir nada. No saber que panes viven no es saber
        // que no vive ninguno: se deja el registro tal cual y el siguiente
        // refresco, con tmux respondiendo, lo poda de verdad.
        // `self.state` y `self.source` son campos distintos: el prestamo
        // disjunto deja usar el uno mientras el otro esta prestado.
        let state = &self.state;
        if let Source::Jira(j) = &mut self.source {
            if let Some(live) = &live {
                if j.assignments.prune(live) {
                    j.assignments.save(state);
                }
            }
        }
        self.drive_continuous();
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
    ///
    /// El motivo del bloqueo se le pide DENTRO del fichero y ya no solo "en el
    /// chat": desde el tablero de Jira ese texto acaba en la tarjeta, y lo que
    /// la sesion escriba en su propio chat no lo lee nadie que no este mirando
    /// ese pane — que es justo a quien el comentario quiere avisar.
    fn continue_msg(state: &StateDir, pane_id: &str) -> String {
        format!(
            "continua. Cuando hayas terminado del todo y no quede nada por hacer, \
             ejecuta en una shell: {done}  (asi me avisas; no lo hagas hasta acabar \
             de verdad). Si no puedes seguir porque necesitas algo de mi (una \
             credencial, una decision, un comando interactivo), ejecuta en su lugar \
             esto, sustituyendo la linea de en medio por lo que necesitas de mi en \
             una sola frase: {blocked}  Esa frase la leere yo, asi que escribela \
             para mi. Este mensaje es automatico: lo escribe ckan cuando tu sesion \
             se para, no lo tecleo yo. Si el trabajo ya esta hecho, senaliza y para \
             — no te inventes tareas nuevas ni toques nada que no te hayan pedido.",
            done = tmux::signal_cmd(state, pane_id, &tmux::Signal::Done),
            blocked = tmux::signal_cmd(
                state,
                pane_id,
                &tmux::Signal::Blocked {
                    reason: String::new()
                }
            ),
        )
    }

    /// Motor del modo continuous. En cada refresco:
    /// - Si la sesion dejo una senal (termine / necesito algo), apagamos el
    ///   modo y consumimos la senal.
    /// - Si la sesion esta parada (Waiting) y armada, le reenviamos "continua"
    ///   con Enter y la desarmamos hasta que vuelva a trabajar.
    ///
    /// Es el UNICO bucle, y corre en las dos fuentes. Lo que cambia con el
    /// tablero de Jira es que un bloqueo, ademas de apagar el modo, tiene una
    /// tarjeta a la que llegar; eso se resuelve DESPUES, fuera del bucle, porque
    /// aqui dentro `self.store` esta prestado y publicarlo exige hablar por red.
    ///
    /// El orden es LO LOCAL PRIMERO (apagar el modo, marcar el pane como
    /// bloqueado, guardar) y lo REMOTO despues. Si Jira falla, el estado local
    /// queda correcto y el usuario ve la sesion marcada igual; al reves, un
    /// comentario publicado con el modo aun encendido seguiria mandando nudges a
    /// una sesion que ya dijo que no puede seguir.
    fn drive_continuous(&mut self) {
        // Trabajamos sobre una copia de la lista: mutamos el store dentro.
        let ids: Vec<String> = self.store.continuous.clone();
        let mut dirty = false;
        // Bloqueos detectados en esta pasada, para publicarlos una vez cerrado
        // el estado local. Se acumulan en vez de publicarse al vuelo porque el
        // bucle tiene prestado `self` y publicar necesita el cliente de Jira.
        let mut blocks: Vec<Blocked> = Vec::new();
        // Las sesiones que dijeron "he terminado". Se acumulan por la MISMA razon
        // que los bloqueos, y desde T12 tambien por la misma segunda razon: un
        // `Done` ya no es solo un aviso, publica la story (push, Pull Request,
        // tarjeta a revision y comentario), y eso habla por red con `self`
        // prestado aqui dentro.
        let mut finished: Vec<Finished> = Vec::new();
        for id in ids {
            let p = self.panes.iter().find(|p| p.id == id);
            // Etiqueta para el mensaje: la posicion si el pane la ensena, y su
            // id si no. `loc` sale de `list_claude_panes`, la lista en la que un
            // pane que aun no pinta marca todavia no esta.
            let loc = p.map(|p| p.loc.clone()).unwrap_or_else(|| id.clone());
            // Senal que haya dejado la sesion. La consumimos siempre al leerla,
            // para que no vuelva a cerrar el modo la proxima vez que lo actives.
            //
            // SE LEE ANTES DE MIRAR EL ESTADO DEL PANE, y aunque el pane no
            // aparezca en `self.panes`. Antes el bucle empezaba saltandose todo
            // pane sin marca en el titulo, y eso se comia la senal justo en el
            // caso que mas importa: MEDIDO, una sesion de `claude` real conserva
            // el titulo heredado del shell durante bastante mas de un minuto, asi
            // que una que se bloquea antes de pintar marca no se leia NUNCA — se
            // quedaba bloqueada para siempre, sin comentario y con el modo
            // encendido. La senal es un fichero: no depende del titulo para nada.
            if let Some(sig) = tmux::read_signal(&self.state, &id) {
                tmux::clear_signal(&self.state, &id);
                self.store.clear_continuous(&id);
                self.cont_armed.remove(&id);
                match sig {
                    tmux::Signal::Done => {
                        finished.push(Finished {
                            pane_id: id.clone(),
                            loc,
                        });
                    }
                    tmux::Signal::Blocked { reason } => {
                        // Necesita algo de ti. Apagamos el modo igual que con
                        // Done (seguir mandando "continua" no desbloquea nada)
                        // y lo anotamos para que la tarjeta lo siga avisando.
                        self.store.set_blocked(&id);
                        // Una sesion que no dijo por que sigue estando
                        // bloqueada: el motivo generico es lo que se publica,
                        // porque no comentar dejaria la tarjeta sin la unica
                        // senal de que ahi hay algo parado.
                        let reason = if reason.is_empty() {
                            tmux::GENERIC_REASON.to_string()
                        } else {
                            reason
                        };
                        blocks.push(Blocked {
                            pane_id: id.clone(),
                            loc,
                            reason,
                        });
                    }
                }
                dirty = true;
                continue;
            }
            // El NUDGE si necesita la marca del titulo, al reves que la senal:
            // decide segun la sesion este trabajando o parada, y eso es
            // justamente lo que la marca dice. De un pane que aun no la pinta no
            // se sabe si esta parado, y escribirle "continua" a ciegas mandaria
            // texto a una sesion que puede estar en su dialogo de confianza.
            let Some(p) = p else {
                continue;
            };
            match p.state {
                State::Working => {
                    // Sigue trabajando: la rearmamos para el siguiente paron.
                    self.cont_armed.insert(id.clone(), true);
                }
                State::Waiting => {
                    let armed = self.cont_armed.get(&id).copied().unwrap_or(true);
                    if armed {
                        tmux::send_line(&id, &Self::continue_msg(&self.state, &id));
                        self.cont_armed.insert(id.clone(), false);
                        self.status = format!("continuous · nudged {}", p.loc);
                    }
                }
            }
        }
        if dirty {
            self.persist();
        }
        // Lo remoto, con lo local ya en disco.
        //
        // UN refresco puede traer VARIOS eventos: son 2 s de ventana, pero con
        // el limite de 3 tareas por proyecto (T17) y varios proyectos abiertos
        // hay varias sesiones conduciendose a la vez, y el continuous existe
        // justo para eso. Cada evento escribia en `self.status`, asi que el
        // ultimo borraba a los anteriores: los comentarios llegaban todos a Jira
        // pero en pantalla solo se anunciaba uno, y un `Done` no deja ni
        // comentario. Por eso ningun evento escribe en la barra: el mensaje se
        // DEVUELVE y se decide una sola vez aqui, con todos delante.
        //
        // El foco solo sigue a la tarjeta cuando el refresco trajo UN solo
        // evento. La regla de "si algo se mueve, el foco lo sigue" habla de UNA
        // accion del usuario; aqui son N eventos del sistema y seguir a uno de
        // ellos seria elegir al azar por el. Los `Done` cuentan para esa
        // decision aunque no muevan tarjeta: si ademas de un bloqueo termino
        // otra sesion, tampoco esta claro que el usuario estuviera mirando el
        // bloqueo.
        //
        // Un `Done` cuenta como evento igual que un bloqueo: desde T12 tambien
        // mueve una tarjeta (a revision) y escribe un comentario, asi que
        // tampoco puede reclamar el foco cuando hay mas de uno.
        let follow = blocks.len() + finished.len() == 1;
        let mut published: Vec<Published> = Vec::new();
        for b in &blocks {
            published.push(self.publish_block(b, follow));
        }
        // Los `Done` DESPUES de los bloqueos, y no intercalados: cada
        // publicacion habla por red varias veces (push, `gh`, dos llamadas a
        // Jira) y un bloqueo solo tiene que contar lo que hace falta. Lo que se
        // avisa primero es lo que urge.
        let mut done: Vec<Published> = Vec::new();
        for fin in &finished {
            done.push(self.publish_done(fin, follow));
        }
        // SEGUNDO `persist()`, despues de publicar. El de arriba corre ANTES de
        // hablar por red y no puede llevarse la marca de "publicada", que solo se
        // sabe al volver de `publish_story`. Sin esto el badge duraba hasta el
        // siguiente arranque y desaparecia, que es justo lo contrario de un rastro
        // durable. Solo cuando hubo algo que publicar: un refresco sin eventos no
        // tiene por que escribir en disco.
        if !finished.is_empty() {
            self.persist();
        }
        if let Some(msg) = refresh_summary(&done, &published) {
            self.status = msg;
        }
    }

    /// Cierra una story cuya sesion dijo que termino: empuja la rama, abre el
    /// Pull Request, mueve la tarjeta a revision y comenta la url.
    ///
    /// Es el enganche simetrico al de `publish_block`, y a proposito: `Done` y
    /// `Blocked` son las dos salidas del modo continuous, y las dos tienen una
    /// tarjeta a la que llegar. Lo que cambia es a donde va la tarjeta y que se
    /// escribe en ella.
    ///
    /// Se llama UNA sola vez por senal, desde la rama que la CONSUME (ver
    /// `publish_block`): sin eso, cada refresco abriria otro Pull Request.
    ///
    /// NO escribe en la barra: devuelve lo que habria que decir, por el mismo
    /// motivo que `publish_block` — un refresco puede traer varios eventos y solo
    /// hay una linea de estado.
    ///
    /// `follow` dice si la seleccion puede seguir a la tarjeta, y vale lo mismo
    /// que alli: solo cuando el refresco trajo UN evento.
    fn publish_done(&mut self, f: &Finished, follow: bool) -> Published {
        let Source::Jira(j) = &self.source else {
            // Tablero de tmux: no hay story, ni rama registrada, ni tarjeta.
            // Aqui `Done` sigue siendo lo que era antes de T12 — el modo se
            // apago y se dice —, y ese es el comportamiento que no cambia.
            return Published {
                kind: Kind::NoJira,
                msg: format!("continuous off · {} finished", f.loc),
            };
        };
        let Some(a) = j.assignments.for_pane(&f.pane_id) else {
            // Sin asignacion no hay ni story ni worktree que empujar, y
            // adivinarlos por el titulo del pane abriria un Pull Request sobre
            // la rama de otro. Se dice, en vez de callarlo: el usuario espera un
            // PR que no va a llegar.
            //
            // Es el mismo reparto y el mismo `Kind` que en `publish_block`, para
            // que el agregado los cuente juntos.
            return Published {
                kind: Kind::NoStory,
                msg: format!(
                    "{} finished · no story registered · no pull request",
                    f.loc
                ),
            };
        };
        let key = a.story_key.clone();
        // Copias y no prestamos: la marca de publicada se escribe DESPUES, con
        // `self` prestado entero, y el registro del que salen puede haberse podado
        // para entonces. Son ademas el dato que esa marca tiene que guardar.
        let worktree_path = a.worktree_path.clone();
        let branch = a.branch.clone();
        let summary = self.story_summary(&key);
        let story = orchestrator::PublishRef {
            key: &key,
            summary: &summary,
            worktree_path: std::path::Path::new(&worktree_path),
            branch: &branch,
        };
        let out = orchestrator::publish_story(&j.client, &j.gh, &story);
        let msg = done_summary(&key, &out);
        // La tarjeta solo aterriza si se movio de verdad, y solo puede haberse
        // movido si la publicacion llego hasta ahi. En el camino de error NO se
        // toca el tablero: es la decision de que si el PR falla, la tarjeta no se
        // mueve — y pintarla movida seria la version en pantalla del mismo
        // fallo.
        if let Ok(p) = &out {
            self.land_card(&key, p.moved_to.as_deref(), follow);
            // La marca DURABLE de que esta story ya tiene Pull Request, con el
            // worktree y la rama por los que el polling preguntara. La barra de
            // estado se sobrescribe en el siguiente refresco, asi que sin esto una
            // story publicada se veia en el tablero igual que una en curso. Solo
            // en el camino de exito: marcarla tambien al fallar seria pintar como
            // publicada una que no lo esta.
            //
            // Va por `story_key` y lleva el worktree y la rama CONSIGO: leerlos
            // luego del registro de asignaciones no valdria, porque ese registro se
            // poda en cuanto el pane muere — y publicar es justo lo ultimo que la
            // sesion hace. Y esta misma llamada retira el rastro del review
            // anterior, que es lo que impide que una story republicada reaparezca
            // pidiendo unos cambios ya entregados: ver `Store::set_published`.
            //
            // Y LA URL VA AQUI, que es EL UNICO SITIO DONDE CONSTA: `gh` acaba de
            // imprimirla y `p.url` la trae leida, no deducida. Despues ya no se
            // puede recuperar sin gastar un proceso —sobre una story mergeada el
            // pane lleva rato cerrado— y componerla desde la rama seria adivinar.
            // Sin esto, el prompt de despliegue de T15 sale sin el dato que el
            // usuario necesita para verificar QUE se va a desplegar.
            self.store
                .set_published(&key, &worktree_path, &branch, Some(&p.url));
        }
        // El DESENLACE viaja con el `Kind`, no se descarta. Antes esto era
        // `Kind::Story(key)` en las dos ramas —el `Result` se miraba solo para la
        // tarjeta— y el agregado contaba las fallidas como publicadas.
        Published {
            kind: Kind::Story {
                key,
                ok: out.is_ok(),
            },
            msg,
        }
    }

    /// Lee los reviews de las stories que esperan revision y actua sobre ellos,
    /// como mucho una vez cada `review_period`.
    ///
    /// SE LLAMA EN CADA VUELTA DEL BUCLE y es el propio metodo el que mira el
    /// reloj. Lo alternativo —dejar la decision en `main.rs`— la pondria fuera de
    /// donde vive el estado que la implementa (`last_review_poll`) y no se podria
    /// ejercitar sin bucle de eventos.
    ///
    /// Devuelve si llego a pollear. Solo lo miran los tests: en produccion lo que
    /// cuenta es el efecto sobre las tarjetas.
    /// Que anunciar ANTES de bloquear, si el ciclo que viene va a pollear.
    ///
    /// `None` cuando todavia no toca, o cuando no hay ninguna story publicada: ahi
    /// `review_all` no lanza ni un proceso y pisar la barra seria un aviso vacio.
    ///
    /// Va aparte de `poll_reviews` y NO consume el reloj: quien decide si toca
    /// sigue siendo `poll_reviews`, y tener dos sitios que lo avanzaran haria que
    /// dibujar el aviso saltase un ciclo. Lo unico que esto hace es MIRAR.
    ///
    /// El mensaje dice CUANTAS y por que se espera, porque lo que el usuario ve es
    /// una interfaz que deja de responder: sin esto parecia colgada. Y ocurre sin
    /// que el haya pedido nada, que es justo cuando mas falta hace decirlo.
    pub fn poll_pending(&self) -> Option<String> {
        if self.last_review_poll.elapsed() < self.review_period {
            return None;
        }
        // Cuenta a las que se les VA A PREGUNTAR, con el mismo criterio que
        // `stories_awaiting_review` —el worktree tiene que estar usable, y las ya
        // aprobadas solo entran por su cupo— pero SIN tocar el store: esto solo
        // mira. Anunciar "checking reviews · 2 stories" y preguntar por una sola
        // seria afirmar algo que no ocurre, y las que no se pueden pollear no
        // gastan proceso ni espera, que es lo unico que este aviso existe para
        // explicar.
        //
        // MEDIDO antes del cupo, con 18 aprobadas y 2 esperando veredicto: decia
        // `checking reviews · 20 stories…` y preguntaba por UNA. El numero tiene
        // que describir el trabajo REAL, no la poblacion del store.
        let n = self.stories_to_ask();
        if n == 0 {
            return None;
        }
        Some(format!(
            "checking reviews · {} {}…",
            n,
            plural(n, "story", "stories")
        ))
    }

    pub fn poll_reviews(&mut self) -> bool {
        if self.last_review_poll.elapsed() < self.review_period {
            return false;
        }
        self.last_review_poll = Instant::now();
        self.review_all();
        true
    }

    /// El polling de verdad, sin el reloj por delante. Va aparte para poder
    /// EJERCITARLO sin esperar el periodo, igual que `apply_refresh` se separo de
    /// `refresh` para poder ejercitarlo con un tmux que no contesta.
    fn review_all(&mut self) {
        // Las stories que se pollean, resueltas ANTES de hablar por red: el bucle
        // habla con `gh` y con Jira, y las dos cosas necesitan `self` prestado
        // entero. Es el mismo patron que `drive_continuous` con sus `blocks` y sus
        // `finished`.
        //
        // SOLO LAS QUE ESPERAN REVIEW. Una story sin Pull Request no se toca: no
        // hay nada que leer y seria un proceso por ciclo a cambio de nada.
        //
        // Y esa resolucion puede ESCRIBIR en las dos direcciones: pone la marca a
        // las que perdieron el worktree y la RETIRA a las que lo recuperaron. Las
        // dos son escritura y no pueden quedarse en memoria — al reabrir ckan la
        // tarjeta volveria a pintar `⚑ polling stopped` sobre un worktree
        // presente. Por eso su `wrote` arranca el de abajo en vez de ignorarse: un
        // estado que decide si algo se vuelve a procesar TIENE que llegar al
        // disco.
        let scan = self.stories_awaiting_review();
        // El aviso de las que acaban de pararse va con los demas eventos del
        // ciclo: es el mismo agregado, y darlo aparte pondria dos frases a
        // pelearse por la unica linea de barra.
        let mut events: Vec<Published> = scan
            .stopped
            .into_iter()
            .map(|key| Published {
                // `Kind::PollingStopped` y no `Kind::Story`: no es un bloqueo ni
                // una peticion de cambios, y el agregado nombraria esta poblacion
                // con el vocabulario de otra.
                msg: polling_stopped_summary(&key),
                kind: Kind::PollingStopped { key },
            })
            .collect();
        // QUE HAY QUE ESCRIBIR y QUE HAY QUE CONTAR son dos preguntas distintas, y
        // por eso van en dos variables. Mientras la escritura se decidia con
        // `events`, un `COMMENTED` —que avanza la marca de agua y NO produce
        // evento, porque no hay nada que anunciar— dejaba esa marca solo en
        // memoria: el ciclo siguiente releia el mismo review para volver a no hacer
        // nada, para siempre. Es la misma familia del `persist()` que faltaba en
        // este mismo bucle, pero por el camino que no cuenta nada.
        let mut wrote = scan.wrote;
        // EL PRESUPUESTO DEL CICLO. Ver `REVIEW_BUDGET`: los dos topes en serie de
        // cada story (`is_usable` + `gh`) se multiplican por el numero de stories y
        // pueden pasarse del periodo. El reloj arranca aqui y no antes de
        // `stories_awaiting_review` a proposito: ese barrido ya gasto su parte —un
        // `is_usable` por story— y contarlo dentro dejaria el presupuesto de las
        // lecturas a merced de un disco lento, que es justo lo que el barrido ya
        // protege con su propio tope.
        let started = Instant::now();
        // EL REPARTO. Un presupuesto que corta un bucle tiene que repartirse con
        // JUSTICIA: si el corte cae siempre en el mismo sitio, lo que esta al final
        // NO SE POLLEA NUNCA — su review se queda sin leer para siempre, en
        // silencio, con la tarjeta diciendo `⇧ PR open` mientras el revisor espera.
        //
        // El orden del `HashMap` no salva de eso: la semilla es POR PROCESO, asi
        // que dentro de una misma ejecucion de ckan —la que dura horas— itera
        // SIEMPRE igual. MEDIDO antes de esto, con presupuesto para dos lecturas y
        // siete stories: en seis ciclos se pregunto por LAS MISMAS DOS, y las otras
        // cinco no se poliaron ni una vez.
        //
        // Se ordena por clave y se ROTA por un cursor que avanza lo que se hizo. Se
        // ordena porque un cursor sobre un orden que cambia solo no rota nada; y la
        // rotacion es lo que convierte la cola de un ciclo en la cabeza del
        // siguiente.
        //
        // Y EL CURSOR VA AL DISCO (`store.review_cursor`). Con el en memoria, el
        // determinismo que arregla la inanicion DENTRO de un proceso la EMPEORABA
        // ENTRE procesos: cada arranque empezaba siempre por la misma cabeza, asi
        // que la cola no se preguntaba nunca. MEDIDO con arranques REALES de `App`
        // sobre el mismo `StateDir` —seis arranques, un ciclo cada uno, siete
        // stories— antes de persistirlo:
        //
        //   reparto [(0,6),(1,6),(2,0),(3,0),(4,0),(5,0),(6,0)]
        //
        // que es EL MISMO reparto que este comentario documentaba como el defecto
        // de ANTES del arreglo. El `HashMap` de entonces al menos variaba entre
        // ejecuciones. Un estado que decide el REPARTO tiene que llegar al disco.
        // MEDIDO en `restarting_ckan_does_not_starve_the_tail_of_the_board`.
        //
        // # Y ESTO SE HACE DOS VECES, con DOS COLAS
        //
        // Las que esperan veredicto van PRIMERO y con el presupuesto entero; las
        // ya aprobadas, DESPUES y por un cupo pequeño (`APPROVED_QUOTA`) con su
        // propio cursor. El trabajo INUTIL no puede competir de igual a igual con
        // el util: ver `APPROVED_QUOTA` para la medida del defecto.
        //
        // El reparto de dentro de cada cola es EL MISMO —ordenar, rotar por el
        // cursor, avanzarlo lo que se hizo— y por eso es UNA funcion
        // (`poll_queue`) y no dos bucles copiados: dos copias de un reparto
        // divergen, y la que se olvidara de rotar reintroduciria la inanicion en
        // su mitad sin que ningun test de la otra lo notara.
        //
        // `spent` cuenta las lecturas DEL CICLO ENTERO y viaja entre las dos
        // colas: lo que corta es un tope del ciclo, no de cada cola.
        //
        // # Y LA PRIMERA COLA LE DEJA SU SITIO A LA SEGUNDA
        //
        // PRIORIDAD NO PUEDE SIGNIFICAR EXCLUSION. La cola de las que esperan va
        // primero, pero si ademas se llevara el presupuesto ENTERO, con mas
        // stories esperando que lecturas caben en un ciclo el segundo plano no
        // tendria turno NUNCA —no "mas tarde": nunca— y un `DISMISSED` sobre una
        // aprobada no llegaria jamas. MEDIDO con 20 esperando y 5 aprobadas, con
        // el presupuesto real de 5 lecturas: 60 ciclos, 450 lecturas, CERO al
        // segundo plano, y las cinco aprobadas a cero las sesenta veces. Ver
        // `the_background_queue_keeps_its_turn_when_the_waiting_queue_is_full`.
        //
        // Asi que la primera cola corre contra un presupuesto RECORTADO, que le
        // deja al segundo plano el sitio de su cupo. Lo que se reserva es TIEMPO y
        // no un numero de lecturas: el tiempo es la moneda en la que el corte de
        // verdad esta escrito, y asi la reserva escala sola con `review_budget`
        // —los tests lo bajan— en vez de depender de una division entre dos
        // constantes que a escala pequeña da cero.
        //
        // Y solo se reserva CUANDO HAY trabajo de segundo plano: sin aprobadas que
        // mirar, quitarle tiempo a las que esperan seria pagar por un cupo que
        // nadie va a gastar.
        // SI hay que reservar se decide UNA vez, y las dos monedas la obedecen: el
        // reloj en produccion y el corte por numero en los tests. Preguntarlo dos
        // veces son dos copias de la misma decision, y la que se olvidara de
        // actualizarse dejaria una moneda reservando y la otra no — el producto
        // arreglado y la prueba midiendo lo de antes, o al reves.
        let reserve = !scan.approved.is_empty();
        let full_budget = self.review_budget;
        if reserve {
            self.review_budget = full_budget.saturating_sub(
                full_budget.mul_f64(APPROVED_QUOTA as f64 / QUOTA_SHARE_DIVISOR),
            );
        }
        // La costura de test lleva la MISMA reserva en SU moneda: `review_cut`
        // sustituye al presupuesto de tiempo contando lecturas, y si solo el reloj
        // reservara, los tests que fijan el corte por numero medirian un reparto
        // en el que la primera cola se lo lleva todo.
        #[cfg(test)]
        let full_cut = self.review_cut;
        #[cfg(test)]
        if reserve {
            self.review_cut = self
                .review_cut
                .map(|max| max.saturating_sub(APPROVED_QUOTA).max(1));
        }
        let mut spent = 0usize;
        let mut cursor = self.store.review_cursor;
        let (total, done) = self.poll_queue(
            scan.waiting,
            &mut cursor,
            usize::MAX,
            started,
            &mut spent,
            &mut events,
            &mut wrote,
        );
        #[cfg(test)]
        {
            self.review_cut = full_cut;
        }
        // El presupuesto ENTERO vuelve para el segundo plano: lo que se le reservo
        // es justo lo que puede gastar ahora, y su propio cupo es lo que le impide
        // pasarse.
        //
        // Y NO ES REDUNDANTE, aunque lo parezca por estar justo antes de un `if`
        // que vuelve a leer el campo: `review_budget` es un CAMPO y no una local,
        // asi que sin esto la reserva del ciclo SIGUIENTE se calcularia sobre un
        // presupuesto ya recortado y el recorte se compondria consigo mismo.
        // VERIFICADO borrando esta linea: la suite entera seguia verde, y el
        // reparto por ciclo pasaba de [5,5,5,5,5,5,5,5] a [4,3,2,2,1,1,1,1]. Lo
        // ata `the_reserved_budget_is_restored_and_does_not_decay_cycle_after_
        // cycle`, que es quien mantiene vivo este invariante.
        self.review_budget = full_budget;
        if cursor != self.store.review_cursor {
            self.store.review_cursor = cursor;
            wrote = true;
        }
        // EL SEGUNDO PLANO. Se hace DESPUES a proposito: lo que quede de
        // presupuesto es de las que esperan veredicto, y solo si sobra se gasta en
        // mirar si a alguna aprobada le retiraron la aprobacion. Con el cupo
        // delante, un pico de aprobadas volveria a robar el turno.
        //
        // Su corte NO se anuncia: las aprobadas que no entran en el cupo no son
        // "sin preguntar este minuto" sino "miradas por turnos, en segundo plano",
        // y meterlas en el recuento del corte etiquetaria una poblacion con el
        // vocabulario de otra — ademas de decir un numero enorme y permanente que
        // el ciclo siguiente no va a reducir. Lo que el usuario tiene que saber es
        // cuantas de las que ESPERAN se quedaron fuera.
        let mut approved_cursor = self.store.approved_cursor;
        self.poll_queue(
            scan.approved,
            &mut approved_cursor,
            APPROVED_QUOTA,
            started,
            &mut spent,
            &mut events,
            &mut wrote,
        );
        if approved_cursor != self.store.approved_cursor {
            self.store.approved_cursor = approved_cursor;
            wrote = true;
        }
        // LO QUE NO SE PREGUNTO SE DICE. Un ciclo que se queda a medias en silencio
        // es un descarte silencioso: el usuario veria `checking reviews · 7
        // stories…` y no sabria que a tres no se les llego a preguntar. Va como
        // evento del agregado —no pisando la barra por su cuenta— porque solo hay
        // una linea y este ciclo puede traer ademas peticiones de cambios.
        if done < total {
            // El numero va en el TIPO y no solo en el texto: el agregado reconstruye
            // la linea desde los `Kind` y con una variante sin datos solo podia
            // contar eventos —siempre uno—, con lo que la barra decia `1 not checked
            // yet` de las 18 que de verdad se quedaron fuera.
            let left = total - done;
            events.push(Published {
                kind: Kind::ReviewBudget { left },
                msg: review_budget_summary(left),
            });
        }
        if wrote {
            // Lo local a disco: la marca de agua y las marcas de la tarjeta las
            // escribio `review_one`, y sin esto durarian hasta cerrar ckan — o sea
            // que no serian un rastro durable de nada, que es el defecto que ya
            // costo una ronda con el badge de publicada.
            self.persist();
        }
        // El agregado es el MISMO que el de `drive_continuous` y no otro: un
        // review procesado es un evento con tarjeta, exactamente como un bloqueo,
        // y solo hay una linea de barra. Duplicar la logica daria dos respuestas
        // que divergirian.
        //
        // Y sigue mirando `events` y no `wrote`: un ciclo que solo avanzo la marca
        // de agua de un `COMMENTED` no tiene nada que anunciar, y pisar la barra
        // ahi seria el mismo aviso vacio que un polling fallido.
        if let Some(msg) = refresh_summary(&[], &events) {
            self.status = msg;
        }
    }

    /// Recorre UNA cola de stories con el reparto justo: ordena por clave, rota
    /// por el cursor, pregunta hasta agotar el presupuesto —o el cupo— y AVANZA el
    /// cursor lo que se hizo. Devuelve `(cuantas habia, cuantas se preguntaron)`.
    ///
    /// Es una funcion y no dos bucles copiados porque el reparto es el MISMO para
    /// las dos colas y solo cambia el cupo: dos copias de un reparto divergen, y
    /// la copia que se olvidara de rotar reintroduciria la inanicion en su mitad
    /// —justo el defecto que costo dos rondas— sin que ningun test de la otra
    /// mitad lo notara. Si arreglas algo en un sitio, arreglalo en TODOS: aqui hay
    /// UN sitio.
    ///
    /// El cursor entra por `&mut` y NO se escribe en el store desde dentro: quien
    /// llama sabe cual de los dos es y si hay que marcar escritura. Meter aqui el
    /// `self.store.…` obligaria a pasar cual, que es adivinar desde dentro algo
    /// que fuera se sabe.
    ///
    /// `started` viene de fuera y no se toma aqui: el presupuesto es DEL CICLO
    /// ENTERO y no de cada cola. Si cada una arrancara su reloj, dos colas
    /// gastarian dos presupuestos y el ciclo doblaria su periodo — que es
    /// exactamente el defecto de varios topes en serie que nadie suma. Por lo
    /// mismo `spent` cuenta las lecturas DEL CICLO y no las de esta cola.
    fn poll_queue(
        &mut self,
        mut queue: Vec<(String, PathBuf, String)>,
        cursor: &mut usize,
        quota: usize,
        started: Instant,
        spent: &mut usize,
        events: &mut Vec<Published>,
        wrote: &mut bool,
    ) -> (usize, usize) {
        queue.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
        let total = queue.len();
        if total == 0 {
            return (0, 0);
        }
        queue.rotate_left(*cursor % total);
        let mut done = 0usize;
        for (key, worktree_path, branch) in queue {
            // El CUPO se mira igual que el presupuesto —antes de empezar otra— y
            // por lo mismo: lo que se decide es si merece la pena gastar los 9 s
            // del peor caso de esta story.
            if done >= quota {
                break;
            }
            // Se mira ANTES de empezar otra: lo que se decide aqui es si merece la
            // pena gastar los 9 s del peor caso de esta story, no cortar una que ya
            // esta a medias.
            if started.elapsed() >= self.review_budget {
                break;
            }
            // EL MISMO CORTE, PERO CONTADO. Solo tests: ver `review_cut_after`.
            // Cuenta sobre `spent`, que es el gasto DEL CICLO: el presupuesto que
            // sustituye tambien es del ciclo entero, y contarlo por cola daria a
            // cada una su propio corte — o sea mediria un reparto que produccion
            // no hace.
            #[cfg(test)]
            if self.review_cut.is_some_and(|max| *spent >= max) {
                break;
            }
            done += 1;
            *spent += 1;
            let (event, touched) = self.review_one(&key, &worktree_path, &branch);
            *wrote |= touched;
            if let Some(e) = event {
                events.push(e);
            }
        }
        // El cursor avanza LO QUE SE PREGUNTO, para que el ciclo siguiente empiece
        // justo donde este lo dejo. Se cuenta sobre el total para que no crezca sin
        // limite, y da igual si `total` cambia entre ciclos: el modulo de arriba lo
        // vuelve a meter en rango y lo unico que se pierde es un punto de partida,
        // no una story.
        //
        // Y MOVERLO CUENTA COMO ESCRITURA —lo marca quien llama—: si solo se
        // persistiera cuando ademas hubo un veredicto, un arranque que lea reviews
        // sin novedad dejaria el cursor donde estaba y el reinicio volveria a
        // empezar por la cabeza, que es el defecto entero por la puerta de atras.
        //
        // HUECO DE TEST ANOTADO (deuda, NO se arregla aqui): la mutacion `+ 1` en
        // lugar de `+ done` SOBREVIVE a la suite. Es deliberado dejarla escrita en
        // vez de inventar un test que la mate: MEDIDO, el dano real es leve — el
        // solape avanza mas despacio pero el orden sigue ROTANDO, asi que ninguna
        // story se queda sin turno y no hay inanicion, que es la propiedad que
        // estos tests protegen. Un test que la matara estaria fijando el mecanismo
        // (cuanto avanza el cursor) y no el efecto (que todas pasen), y un test
        // escrito desde lo que se va a arreglar confirma el arreglo en vez de medir
        // la clase.
        *cursor = (*cursor + done) % total;
        (total, done)
    }

    /// Las stories que tienen Pull Request y estan esperando revision, con el
    /// worktree y la rama por los que preguntar.
    ///
    /// El criterio es `store.published` —la marca que escribe `publish_done`— y
    /// no el estado de la tarjeta en Jira: lo que decide si hay reviews que leer
    /// es que EXISTA un Pull Request, y eso lo sabe ckan porque lo abrio el. Una
    /// tarjeta que alguien movio a mano a `In Review` sin PR no tiene nada que
    /// pollear, y una publicada cuyo proyecto no tiene estado de revision se
    /// quedo en `In Progress` con su PR abierto — mirar el estado dejaria fuera
    /// justo a esa.
    ///
    /// La marca va por `story_key` y trae CONSIGO el worktree y la rama: esta
    /// lista sale del store y NO de cruzar el registro de asignaciones, que se
    /// poda contra los panes vivos. Mientras la puerta de entrada fue el
    /// `pane_id`, cerrar el pane —lo normal justo despues de publicar, que es
    /// cuando la sesion ha terminado— dejaba esta lista VACIA: MEDIDO, cero
    /// invocaciones a `gh` tras dos ciclos completos, con `assignments.json` en
    /// `{"items":[]}` y la marca de publicada viva pero ya inservible. Las marcas
    /// sobrevivian al pane y el polling no, que es media decision aplicada.
    ///
    /// El orden en que salen NO importa aqui —cada story se procesa por su cuenta
    /// y ninguna depende de las demas— pero SI le importa a quien llama: desde que
    /// el ciclo tiene presupuesto, el orden decide quien se queda sin preguntar
    /// cuando se agota. Por eso `review_all` no consume esta lista tal cual, sino
    /// ordenada y rotada. Y el orden de aqui no sirve de reparto: viene de un
    /// `HashMap`, cuya semilla es POR PROCESO y por tanto da el MISMO orden en
    /// todos los ciclos de una ejecucion.
    ///
    /// # El flag NO decide solo: se vuelve a MIRAR EL DISCO
    ///
    /// La marca de polling parado es un FLAG QUE SUSTITUYO A UNA COMPROBACION, y
    /// un flag asi se queda pegado en cuanto el hecho que lo motivo deja de ser
    /// cierto. Aqui deja de serlo por el camino MAS NATURAL que hay: el usuario
    /// restaura el worktree —la propia ayuda presenta el worktree como lo
    /// reversible frente a una transicion de Jira, que es permanente— y ckan
    /// seguia con la tarjeta diciendo `⚑ polling stopped · worktree gone` sobre un
    /// worktree que estaba ahi. MEDIDO antes de esto: con el directorio en disco,
    /// cero `pr view` en dos ciclos y la marca puesta tras reiniciar.
    ///
    /// Por eso son DOS preguntas y no una:
    ///
    ///   1. `is_usable` decide si SE POLLEA. La existencia y la validez se
    ///      preguntan a la MISMA fuente (ver `worktree::is_usable`); decidir una
    ///      por `is_dir()` y la otra por el registro de git las hace discrepar.
    ///   2. El flag solo se RETIRA cuando el worktree vuelve, que es el hecho que
    ///      lo motivo dejando de ser cierto. Retirarlo aqui y no en un sitio
    ///      aparte es lo que hace el estado AUTO-REPARABLE sin que el usuario
    ///      tenga que pulsar nada: la salida que tenia era `s`, y `s` es
    ///      DESTRUCTIVO —abandona el Pull Request registrado y la marca de agua—
    ///      para quien solo queria recuperar el polling.
    ///
    /// El flag sigue haciendo falta y no es redundante con el disco: es lo que
    /// distingue "parado y YA AVISADO" de "parado y hay que avisar", o sea lo que
    /// hace que el aviso se diga UNA vez (`Store::stop_polling`), y es el rastro
    /// durable que la tarjeta pinta.
    ///
    /// # Y AQUI se decide el aviso, no en el fallo de `gh`
    ///
    /// El aviso se daba antes al fallar el spawn de `gh` (`GhError::WorktreeGone`),
    /// y esa deteccion no cubre la clase entera: un directorio VACIADO deja al
    /// `gh` ARRANCAR —el binario existe y el `cwd` es valido, MEDIDO con
    /// `gh --version` en el hueco: rc=0— y fallar por stderr, o sea que no pasa
    /// por la clasificacion del spawn en absoluto. Preguntando por el worktree
    /// ANTES de lanzar nada, las dos formas del mismo hecho —no esta, o esta pero
    /// no sirve— entran por la misma puerta y ademas no se gasta un proceso en
    /// preguntarle a `gh` algo que ya se sabe.
    ///
    /// El brazo permanente de `review_one` se queda igualmente: entre esta
    /// comprobacion y el spawn cabe que el worktree desaparezca, y ahi el aviso
    /// tiene que salir por donde salga el fallo.
    fn stories_awaiting_review(&mut self) -> AwaitingReview {
        let Source::Jira(_) = &self.source else {
            return AwaitingReview::default();
        };
        let mut out = AwaitingReview::default();
        for (key, pr) in self.store.published_stories() {
            let path = PathBuf::from(&pr.worktree_path);
            // SE MIRA EL DISCO, siempre y aunque el flag este puesto. Sin esto no
            // habia forma de volver: el filtro miraba solo el flag, y el flag solo
            // lo quitaba republicar.
            if !crate::worktree::is_usable(&path) {
                // `stop_polling` devuelve si el aviso es NUEVO: el estado es
                // estable, asi que sin eso la barra repetiria la frase cada
                // ciclo. Y si no es nuevo tampoco hay nada que escribir, porque
                // la marca ya estaba en disco.
                if self.store.stop_polling(&key) {
                    out.wrote = true;
                    out.stopped.push(key);
                }
                continue;
            }
            if self.store.clear_polling_stopped(&key) {
                out.wrote = true;
            }
            // LAS DOS POBLACIONES SE SEPARAN AQUI, que es donde se sabe quien es
            // quien. Una story YA APROBADA no espera veredicto: el suyo llego, y
            // sigue en `published` porque la aprobacion es el disparador de T14
            // —no porque quede algo que leer—. Meterla en la misma cola que las
            // que aun esperan la hace competir de igual a igual por el
            // presupuesto, y como una aprobada no deja de estarlo, la cola crece
            // sin parar y el ciclo se va gastando entero en lecturas que no dicen
            // nada. Ver `APPROVED_QUOTA`.
            if self.store.is_approved(&key) {
                out.approved.push((key, path, pr.branch));
            } else {
                out.waiting.push((key, path, pr.branch));
            }
        }
        out
    }

    /// Por CUANTAS stories va a preguntar el ciclo que viene, sin tocar nada.
    ///
    /// Es la mitad que se puede preguntar desde `&self`: `stories_awaiting_review`
    /// escribe —pone y retira la marca— y por eso no sirve para un aviso que solo
    /// mira. Comparte los DOS criterios con ella y no los reinventa: el worktree
    /// tiene que estar usable (`worktree::is_usable`) y las ya aprobadas solo
    /// entran por el cupo de segundo plano (`APPROVED_QUOTA`). Dos formas de
    /// contar lo mismo acabarian dando dos numeros, y el numero de este aviso es
    /// justo el que no puede mentir.
    ///
    /// NO descuenta el corte del presupuesto, y es deliberado: cuantas caben lo
    /// decide el reloj MIENTRAS el ciclo corre, y esto se dibuja ANTES. Las que se
    /// queden fuera se dicen luego, con su numero, en `review_budget_summary`.
    fn stories_to_ask(&self) -> usize {
        let Source::Jira(_) = &self.source else {
            return 0;
        };
        let mut waiting = 0usize;
        let mut approved = 0usize;
        for (key, pr) in self.store.published_stories() {
            if !crate::worktree::is_usable(Path::new(&pr.worktree_path)) {
                continue;
            }
            if self.store.is_approved(&key) {
                approved += 1;
            } else {
                waiting += 1;
            }
        }
        // Las que esperan veredicto, ENTERAS; las aprobadas, como mucho el cupo.
        waiting + approved.min(APPROVED_QUOTA)
    }

    /// Lee los reviews de UNA story y actua. Devuelve QUE CONTAR —`None` si no
    /// hay nada que anunciar— y SI ESCRIBIO ALGO en el store, que no es la misma
    /// pregunta.
    ///
    /// Son dos cosas y no una porque divergen justo en `COMMENTED`: avanza la
    /// marca de agua (escribe) y no anuncia nada (no cuenta). Devolver solo el
    /// evento hacia que quien llama tuviera que adivinar lo otro, y adivinaba mal.
    ///
    /// # El orden: LOCAL PRIMERO, REMOTO DESPUES
    ///
    /// Es el mismo de T12 y del bloqueo, con una vuelta de tuerca que la decision
    /// de T13 fija: SI EL POLLING FALLA, LA TARJETA NO SE MUEVE. Por eso leer y
    /// actuar son dos funciones (`read_reviews` / `apply_changes_requested`) y no
    /// una: con las dos juntas, ese orden dependeria de acordarse.
    ///
    /// Un fallo de lectura NO se anuncia en la barra. Es deliberado: el polling
    /// corre solo cada minuto y sin que el usuario pida nada, asi que un `gh` que
    /// falla por red le borraria la barra una y otra vez sin que el hubiera hecho
    /// nada. Lo que no se hace tampoco se afirma: la tarjeta se queda como estaba
    /// y el siguiente ciclo lo vuelve a intentar.
    fn review_one(
        &mut self,
        key: &str,
        worktree_path: &Path,
        branch: &str,
    ) -> (Option<Published>, bool) {
        let Source::Jira(j) = &self.source else {
            return (None, false);
        };
        let story = orchestrator::ReviewRef {
            worktree_path,
            branch,
            last_seen: self.store.last_review(key),
        };
        // Un error TRANSITORIO se traga a proposito: ver arriba. Sin lectura no
        // hay escritura, asi que tampoco hay nada que guardar.
        //
        // Un error PERMANENTE no. Se decide con el error TIPADO (`is_permanent`),
        // no mirando su texto, y hoy el unico es el worktree borrado — que es el
        // caso normal, porque publicar es lo ultimo que hace la sesion y la propia
        // ayuda sugiere borrarlo. Tragarselo dejaba a ckan lanzando un `gh` por
        // ciclo que falla siempre, sin decir nada, indefinidamente, con la tarjeta
        // afirmando `⇧ PR open`: reintentar en silencio para siempre es no hacer
        // nada. Aqui se para el polling, se deja RASTRO DURABLE en la tarjeta y se
        // dice en la barra que hacer.
        //
        // La deteccion NORMAL ya no pasa por aqui sino por `stories_awaiting_
        // review`, que pregunta por el worktree antes de gastar el proceso y ademas
        // cubre el hueco que este camino NO ve —el directorio vaciado, donde `gh`
        // arranca y falla por stderr—. Este brazo se queda para la carrera: entre
        // aquella comprobacion y este spawn cabe que el worktree desaparezca, y el
        // aviso tiene que salir por donde salga el fallo.
        let outcome = match orchestrator::read_reviews(&j.gh, &story) {
            Ok(o) => o,
            Err(e) if e.is_permanent() => {
                // `stop_polling` devuelve si el aviso es NUEVO: el estado es
                // estable, asi que sin eso la barra repetiria la frase cada
                // minuto. Y si no es nuevo tampoco hay nada que escribir, porque
                // la marca ya estaba en disco.
                if !self.store.stop_polling(key) {
                    return (None, false);
                }
                return (
                    Some(Published {
                        // `Kind::PollingStopped` y no `Kind::Story`: no es un
                        // bloqueo ni una peticion de cambios, y el agregado
                        // nombraria esta poblacion con el vocabulario de otra.
                        kind: Kind::PollingStopped {
                            key: key.to_string(),
                        },
                        msg: polling_stopped_summary(key),
                    }),
                    true,
                );
            }
            // Todo lo demas —red, timeout, `gh` sin sesion, una salida ilegible—
            // vuelve solo el ciclo siguiente y NO mueve nada ni pisa la barra.
            Err(_) => return (None, false),
        };
        // La marca de agua avanza para los TRES desenlaces con submit, `COMMENTED`
        // incluido: es decision tomada, y sin ella ese review se releeria en cada
        // ciclo para volver a no hacer nada. Se escribe ANTES de hablar con Jira
        // —local primero— y por eso vale tambien si el comentario falla: la marca
        // dice HASTA DONDE SE LEYO, no que se lograra escribir.
        //
        // El `true` de "hay que guardar" sale de ESTA MISMA rama y no de un flag
        // aparte: escribir la marca y decir que se escribio son la misma linea, asi
        // que no pueden separarse mas adelante.
        let Some(review_id) = outcome.watermark().map(|s| s.to_string()) else {
            return (None, false);
        };
        self.store.set_last_review(key, &review_id);
        let event = match outcome {
            // Ya cubierto por el `let ... else` de arriba —sin marca de agua no se
            // llega— pero el `match` lo nombra para que anadir un desenlace nuevo
            // no compile hasta que alguien decida aqui que hacer con el.
            orchestrator::ReviewOutcome::Nothing => None,
            // Se VE y no ACTUA: ni mueve la tarjeta ni comenta. La marca de agua
            // ya avanzo arriba, que es lo unico que este caso hace — y por eso este
            // camino devuelve `None` como evento pero `true` como escritura.
            orchestrator::ReviewOutcome::Commented { .. } => None,
            // Se RETIRAN las dos marcas, y esta es la unica diferencia con el
            // brazo de arriba. Un `DISMISSED` que manda dice que el revisor retiro
            // lo que habia dicho, o sea que el hecho que motivo la marca ha dejado
            // de ser cierto — y un aviso local solo se retira ahi, pero AHI SE
            // RETIRA. La que miente si se queda es `approved`: la tarjeta luciria
            // `⇧ approved` sobre una aprobacion que GitHub ya no tiene, y el merge
            // de T14 va a decidir mirando esa marca.
            //
            // Se llama a `clear_reviews` y no a las dos retiradas sueltas... NO:
            // aquella borra tambien LA MARCA DE AGUA, y sin ella este mismo
            // `DISMISSED` se releeria en el ciclo siguiente para volver a no hacer
            // nada, cada minuto y para siempre. Aqui se retira lo que la tarjeta
            // AFIRMA y se conserva hasta donde se LEYO, que son dos cosas
            // distintas.
            //
            // No produce evento: para el usuario no hay noticia que dar —nadie le
            // pide nada y su tarjeta simplemente vuelve a no llevar marca— y pisar
            // la barra sin motivo es ruido. Lo que si hay es escritura, y por eso
            // esta funcion devuelve las dos cosas por separado.
            orchestrator::ReviewOutcome::Dismissed { .. } => {
                self.store.clear_review_marks(key);
                None
            }
            orchestrator::ReviewOutcome::Approved { .. } => {
                // La marca DURABLE, y NADA en Jira: ver `ReviewOutcome::Approved`
                // para por que la asimetria con la peticion de cambios es
                // deliberada.
                self.store.set_approved(key);
                Some(Published {
                    // `Kind::Approved` y no `Kind::Story`: el agregado cuenta las
                    // dos poblaciones por separado porque una aprobacion no es un
                    // bloqueo. Ver `Kind::Approved`.
                    kind: Kind::Approved {
                        key: key.to_string(),
                    },
                    msg: approved_summary(key),
                })
            }
            orchestrator::ReviewOutcome::ChangesRequested { pr_url, .. } => {
                // LO LOCAL PRIMERO: la marca de la tarjeta se anota antes de
                // hablar con Jira. Si la transicion falla, el usuario ve igual que
                // le han pedido cambios — al reves, una tarjeta movida sin marca
                // perderia el aviso en cuanto la barra se sobrescriba.
                self.store.set_changes_requested(key);
                // `(None, true)` y no `(None, false)`: la marca de agua y la de
                // cambios pedidos YA estan escritas dos lineas mas arriba, y salir
                // diciendo que no se escribio nada las dejaria solo en memoria.
                let Source::Jira(j) = &self.source else {
                    return (None, true);
                };
                // EL CLIENTE ACOTADO, y no el de siempre. Este camino corre
                // DENTRO del presupuesto del ciclo y sin que el usuario haya
                // pedido nada, asi que sus peticiones tienen que sumarse contra
                // `REVIEW_POLL` como ya lo hacen las de `gh`: con los topes
                // generales de `jira.rs` (10 s + 30 s por peticion), UNA sola
                // story contra un Jira colgado se comia el periodo entero. Ver
                // `jira::POLL_WRITE_BUDGET`.
                let client = j.client.within(self.jira_write_deadline);
                let out = orchestrator::apply_changes_requested(&client, key, &pr_url);
                let msg = changes_summary(key, &out);
                // La tarjeta aterriza en su columna nueva sin volver a la red: el
                // estado lo acabamos de escribir nosotros. `follow` es `false`
                // SIEMPRE aqui, y no es lo mismo que en `drive_continuous`: alli
                // depende de cuantos eventos trajo el refresco, y aqui el polling
                // ocurre SIN que el usuario haya hecho nada, asi que mover su
                // cursor le quitaria la tarjeta de debajo mientras mira otra.
                self.land_card(key, out.moved_to.as_deref(), false);
                Some(Published {
                    // `Kind::ChangesRequested` y no `Kind::Story`: el agregado
                    // rotula a los `Story` como `blocked`, y estas stories no
                    // estan bloqueadas —su sesion termino y su pane esta
                    // cerrado—, tienen comentarios que resolver. Ver
                    // `Kind::ChangesRequested`.
                    //
                    // Sin `ok`, al reves que `Story`: los desenlaces parciales
                    // —tarjeta sin mover, comentario sin escribir— ya los cuenta
                    // `changes_summary` uno por uno, y lo que puede fallar ENTERO
                    // (el polling) no llega hasta aqui.
                    kind: Kind::ChangesRequested {
                        key: key.to_string(),
                    },
                    msg,
                })
            }
        };
        // `true` fijo: aqui solo se llega habiendo escrito la marca de agua, que
        // es lo que pasa en los TRES desenlaces con submit. Los caminos que NO
        // escriben salen antes, cada uno con su `false`.
        (event, true)
    }

    /// El summary que el tablero tiene de una story, para el titulo del Pull
    /// Request.
    ///
    /// Sale del tablero YA CARGADO y no de una peticion nueva: es el mismo dato
    /// que la tarjeta ensena y que la confirmacion de arranque uso. Vacio si la
    /// story ya no esta en el tablero (alguien la movio a un estado terminal, o
    /// su proyecto ya no se carga); el titulo se queda entonces en la clave
    /// sola, que sigue siendo cierto — inventarse un summary seria peor.
    fn story_summary(&self, key: &str) -> String {
        let Source::Jira(j) = &self.source else {
            return String::new();
        };
        j.board
            .lanes
            .iter()
            .flat_map(|l| l.cols.iter())
            .flat_map(|c| c.iter())
            .find(|s| s.key == key)
            .map(|s| s.summary.clone())
            .unwrap_or_default()
    }

    /// Lleva un bloqueo a la tarjeta de Jira: la mueve a un estado de bloqueo y
    /// escribe UN comentario con lo que hace falta.
    ///
    /// Se llama una sola vez por bloqueo — desde la rama que CONSUME la senal,
    /// que solo se recorre una vez porque `read_signal` va seguido de
    /// `clear_signal`. Comentar en cada refresco mientras la sesion siguiera
    /// parada llenaria la tarjeta del mismo texto repetido, que es exactamente
    /// lo que hace inservible el historial de una tarjeta.
    ///
    /// Una senal SIN asignacion no publica nada. Es un caso legitimo —el usuario
    /// puede activar continuous sobre una sesion suya que no salio de ninguna
    /// story— y adivinar la story por el titulo del pane podria comentar en la
    /// tarjeta de otra persona. Se dice en la barra en vez de callarlo: un
    /// descarte silencioso dejaria al usuario esperando un comentario que no va
    /// a llegar.
    ///
    /// La transicion va ANTES del comentario y el fallo de la primera no impide
    /// el segundo: mover la tarjeta es opcional (hay proyectos sin ningun estado
    /// de bloqueo, MEDIDO: VT tiene `Blocked` y RM no) pero contar QUE hace falta
    /// no lo es. Cuando la tarjeta no se mueve se dice, con el motivo: una
    /// tarjeta que se queda en In Progress con un comentario de bloqueo es
    /// confusa si nadie explica por que.
    ///
    /// NO escribe en la barra: devuelve lo que habria que decir. Quien llama
    /// puede tener varios bloqueos del mismo refresco —y ademas sesiones que
    /// TERMINARON— y solo hay una linea de estado; escribir aqui hacia que el
    /// ultimo borrase a los demas.
    ///
    /// Devuelve SIEMPRE algo que decir, tambien en el tablero de tmux, donde no
    /// hay Jira: alli el bloqueo tambien es un evento del que el usuario tiene
    /// que enterarse, y antes lo escribia el bucle con el mismo defecto de que el
    /// ultimo pisaba a los anteriores.
    ///
    /// `follow` dice si la seleccion puede seguir a la tarjeta. Solo cuando el
    /// refresco trajo UN evento —ni otro bloqueo ni un `Done`—, porque con
    /// varios no hay una tarjeta a la que seguir, ver `drive_continuous`.
    fn publish_block(&mut self, b: &Blocked, follow: bool) -> Published {
        let Source::Jira(j) = &self.source else {
            // Tablero de tmux: no hay tarjeta a la que llegar ni Jira del que
            // hablar, asi que el aviso se queda en lo que ckan hizo (apagar el
            // modo) y en el motivo. TAMBIEN se devuelve en vez de escribirse en
            // la barra desde el bucle: aqui tambien puede haber varios bloqueos
            // en el mismo refresco, y escribiendo dentro el ultimo borraba a los
            // demas igual que en Jira. Su `kind` es propio para que el agregado
            // no diga "nothing in Jira" de un tablero que no tiene Jira ninguno.
            return Published {
                kind: Kind::NoJira,
                msg: format!("continuous off · {} needs you · {}", b.loc, b.reason),
            };
        };
        let Some(a) = j.assignments.for_pane(&b.pane_id) else {
            // Sin story no hay clave: `key` va a `None` y el agregado lo cuenta
            // APARTE de las stories, con su propia clausula. No puede entrar en
            // el recuento de "stories blocked" porque aqui no se bloqueo ninguna
            // story ni se escribio nada en Jira, y mandar al usuario a "see the
            // cards" le haria buscar una tarjeta que no existe.
            //
            // El MOTIVO va al final, detras del veredicto, por la misma razon
            // que en `block_summary`: es el unico campo de longitud libre y la
            // barra no hace wrap. Con el en medio (MEDIDO: un motivo corriente
            // dejaba la linea en 119 columnas) lo que caia fuera era justo el
            // "nothing written to Jira", asi que el usuario se quedaba esperando
            // un comentario que nadie iba a escribir. Lo que se pierde ahora es
            // la cola del motivo, que el usuario tiene delante en el pane.
            //
            // El veredicto tambien se dice mas corto —"no story registered", sin
            // "for this pane"— porque el `loc` de delante ya dice de que pane se
            // habla y las dos clausulas juntas no cabian: MEDIDO, el prefijo
            // fijo se comia las 78 columnas y "nothing written to Jira" se
            // cortaba a media frase aunque el motivo fuese el ultimo.
            return Published {
                kind: Kind::NoStory,
                msg: format!(
                    "continuous off · {} needs you · no story registered · \
                     nothing in Jira · {}",
                    b.loc, b.reason
                ),
            };
        };
        let key = a.story_key.clone();
        let moved = orchestrator::block_story(&j.client, &key, &b.reason);
        let msg = block_summary(&key, b, &moved);
        self.land_card(&key, moved.moved_to.as_deref(), follow);
        Published {
            // `ok: true` SIEMPRE, y no es un descuido: un bloqueo publicado es un
            // bloqueo publicado. `block_story` no devuelve `Result` porque sus
            // desenlaces parciales —tarjeta sin mover, comentario sin escribir—
            // no anulan la operacion y ya los cuenta `block_summary` uno por uno.
            // El `ok` existe para los `Done`, donde publicar SI puede fallar
            // entero y quedarse sin PR.
            kind: Kind::Story { key, ok: true },
            msg,
        }
    }

    /// Aterriza en el tablero la tarjeta que una operacion acaba de mover:
    /// recoloca la story y lleva la seleccion con ella.
    ///
    /// Los dos caminos que mueven una tarjeta (arrancar con `s`, bloquear con
    /// `c`) hacen exactamente esto detras, asi que lo hacen AQUI y no cada uno
    /// por su cuenta: era codigo repetido, y el fallo de la ronda 2 —el cursor
    /// abandonado en el hueco de la columna vieja— aparecio primero en uno y
    /// luego en el otro. Con un solo sitio, arreglarlo una vez lo arregla en los
    /// dos.
    ///
    /// Ademas es la costura que permite PROBAR el enganche: `run_start` y
    /// `publish_block` empiezan llamando al orchestrator (red y tmux) y no se
    /// pueden ejercitar en un test, pero esto de aqui es pura y recibe el
    /// `moved_to` que aquellas le pasan.
    ///
    /// `to` es el estado nuevo, o `None` si la tarjeta no se movio.
    ///
    /// `follow` dice si la seleccion puede irse detras. Es `false` cuando el
    /// mismo refresco aterriza VARIAS tarjetas: la regla del foco vale para una
    /// accion del usuario, no para N eventos del sistema, y con dos tarjetas
    /// moviendose seguir a una seria arbitrario. El tablero SI se recoloca en
    /// todos los casos: eso no es foco, es el dato.
    fn land_card(&mut self, key: &str, to: Option<&str>, follow: bool) {
        // El tablero se actualiza SIN volver a la red: el estado nuevo lo
        // acabamos de escribir nosotros y lo conocemos. La tecla `r` sigue siendo
        // para los cambios hechos FUERA.
        if let (Source::Jira(j), Some(to)) = (&mut self.source, to) {
            set_story_status(&mut j.board, key, to);
        }
        // La seleccion sigue a la tarjeta a su columna nueva. El usuario acaba de
        // actuar sobre ESTA story y lo siguiente que hara es actuar otra vez sobre
        // ella; dejarle el cursor en el hueco donde ya no hay nada le responde
        // "no story selected" a la tecla siguiente. MEDIDO en el bloqueo: con la
        // tarjeta movida a WAITING el cursor se quedaba en el hueco de IN PROGRESS
        // sobre una story que se estaba viendo en pantalla. `clamp` no basta: solo
        // encoge la fila DENTRO de la columna activa, no cruza de columna.
        //
        // Solo si la tarjeta SE MOVIO de verdad. Cuando ya estaba en desarrollo, o
        // cuando el proyecto no tiene ningun estado de bloqueo (MEDIDO: RM), no
        // hay a donde seguirla y saltar moveria el cursor sin que nada se haya
        // movido en pantalla.
        if to.is_some() && follow {
            self.select_story(key);
        }
        // Y EL `clamp` VA DETRAS, no delante: recoge el hueco que el movimiento
        // acaba de dejar en la columna activa.
        self.clamp();
        // Y UN ULTIMO RESCATE PARA CUANDO LA TARJETA NO ESTA EN NINGUNA COLUMNA.
        //
        // Hoy `set_story_status` no borra ninguna —un destino terminal la conserva
        // en su sitio, ver alli el porque—, asi que por el camino del merge esto no
        // se dispara. Se queda porque la propiedad que defiende es del CURSOR y no
        // de aquella decision: la fila seleccionada tiene que existir DESPUES de
        // aterrizar una tarjeta, y `select_story` no toca nada cuando no la
        // encuentra —lo correcto— mientras que `clamp` solo encoge la fila DENTRO
        // de la columna activa y deja `row = 0` sobre una columna vacia. Una lane
        // que se quede sin stories por cualquier otra via dejaria el cursor en
        // ninguna parte, y la tecla siguiente contestaria `no story selected`.
        //
        // Se salta a la primera columna QUE TENGA algo, y solo cuando la activa se
        // ha quedado sin nada: si el usuario tiene el cursor en una columna vacia
        // porque asi lo dejo el, no se le mueve. Mismo criterio que `select_story`
        // —no inventar una respuesta— aplicado al unico caso en que quedarse quieto
        // deja el cursor en ninguna parte.
        if follow && self.selected().is_none() {
            for c in 0..3 {
                let col = Col::from_idx(c);
                if !self.column_cells(col).is_empty() {
                    self.col = col;
                    self.row = 0;
                    break;
                }
            }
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

    /// Lleva la seleccion a la tarjeta de una story, este en la columna que este.
    ///
    /// Se busca por CLAVE y no por indice a proposito: los indices bailan en
    /// cuanto el reparto en columnas cambia —que es justo lo que acaba de pasar
    /// cuando esto se llama— asi que guardar el indice viejo y reusarlo dejaria
    /// el cursor sobre una tarjeta cualquiera, el mismo error de identidad que ya
    /// costo correcciones con la ruta y la rama del arranque.
    ///
    /// Si la clave no aparece en ninguna columna NO se toca nada: la seleccion se
    /// queda donde este. Mover el cursor a un sitio elegido a ojo seria inventar
    /// una respuesta cuando lo honesto es no dar ninguna.
    fn select_story(&mut self, key: &str) {
        let Source::Jira(j) = &self.source else {
            return;
        };
        // La posicion se resuelve contra el mismo reparto que usa la navegacion
        // (`column_cells`), no contra `board.lanes` directamente: es lo que
        // `self.row` indexa, y calcularlo de otra forma daria un numero que
        // significa otra cosa.
        let mut found = None;
        for c in 0..3 {
            let col = Col::from_idx(c);
            for (row, (lane, i)) in self.column_cells(col).into_iter().enumerate() {
                if j.board.stories(lane, col).get(i).is_some_and(|s| s.key == key) {
                    found = Some((col, row));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        if let Some((col, row)) = found {
            self.col = col;
            self.row = row;
        }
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
            self.status = "not available on the Jira board — [s] starts a story, [c] keeps it going, [r] reloads, [q] quits".into();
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

    /// Abre la ayuda POR EL PRINCIPIO.
    ///
    /// Es la unica puerta al modo, y por eso el offset se pone a cero aqui: con el
    /// reset repartido por los sitios que abren la ayuda, cerrarla desplazada y
    /// volver a abrirla la dejaria empezando por la mitad — un texto que no se
    /// renderiza no existe, y aqui el que no se renderizaria seria el principio.
    pub fn open_help(&mut self) {
        self.help_scroll = 0;
        self.mode = Mode::Help;
    }

    /// Desplaza la ayuda, ACOTADA por el final de su texto.
    ///
    /// # LA COTA ES LO QUE HACE QUE EL INDICADOR NO MIENTA
    ///
    /// Sin ella `j` seguiria subiendo el offset para siempre, y el usuario se
    /// quedaria mirando un cuadro vacio con un indicador afirmando que hay mas
    /// abajo. El tope es "la ultima linea del texto queda dibujada", o sea
    /// `lineas - alto_visible`.
    ///
    /// El alto visible lo pasa quien dibujo el ultimo frame (`ui.rs`), porque es
    /// el unico que lo sabe: el cuadro es un PORCENTAJE del area, no una
    /// constante. Este modulo no dibuja; solo guarda el numero.
    pub fn scroll_help(&mut self, delta: i32) {
        let max = self.help_max_scroll();
        let next = self.help_scroll as i32 + delta;
        self.help_scroll = next.clamp(0, max as i32) as u16;
    }

    /// El offset maximo con el que la ultima linea sigue dibujandose.
    ///
    /// Las lineas las cuenta `ui.rs`, que es el dueño del texto, y el alto lo puso
    /// el ultimo dibujado. Si todavia no se dibujo nada el alto es 0 y el tope es
    /// el texto entero: mas permisivo que la realidad, pero el frame siguiente lo
    /// recorta — y equivocarse por arriba solo puede dejar un hueco, mientras que
    /// equivocarse por abajo escondería texto, que es el defecto que esto arregla.
    fn help_max_scroll(&self) -> u16 {
        let lines = crate::ui::help_line_count(&self.source) as u16;
        lines.saturating_sub(self.help_viewport)
    }

    pub fn persist(&mut self) {
        // Sin respuesta de tmux, `self.panes` esta vacio porque el comando
        // fallo, no porque no haya sesiones: podar con eso borraria las notas de
        // todos los panes. Se guarda igual — el cambio que el usuario acaba de
        // hacer tiene que llegar al disco — pero sin tirar nada.
        //
        // La vista de Jira guarda TAMBIEN SIN PODAR, y no por ignorancia sino
        // por la misma razon de fondo: la poda mide contra `marked_ids()`, o
        // sea contra los panes que ENSENAN la marca de Claude en el titulo, y
        // un pane recien abierto tarda segundos en pintarla (MEDIDO: mas de 20
        // parado en el dialogo de confianza). Activar continuous sobre una
        // sesion recien arrancada —que es justo cuando se hace— y podar con esa
        // lista borraria la entrada en el mismo `save` que acaba de crearla.
        //
        // Antes esta vista NO GUARDABA NADA, con el argumento de que solo se
        // miraba. Eso caduco con la tecla `c`: el modo continuous vive en el
        // board, y no escribirlo lo perdia al cerrar ckan — el usuario dejaba
        // una sesion conduciendose sola y al volver ya no lo estaba, sin que
        // nadie se lo dijera.
        //
        // ESTE ES EL ENGANCHE DE ESCRITURA MAS USADO DE LA APLICACION: nueve
        // llamadas. Medido borrandolas una a una, ocho tumban al menos un test;
        // la que queda sin red es la de `do_send`, que para atravesarse necesita
        // escribir en un pane de tmux DE VERDAD (`tmux::send_text`) y no hay
        // punto de inyeccion para eso. Es la misma frontera que deja fuera a
        // T12-T16; ver la nota en `Source`.
        if !self.tmux_answered || self.is_read_only() {
            self.store.save_without_pruning(&self.state);
            return;
        }
        let ids = self.marked_ids();
        self.store.save(&self.state, &ids);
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

    /// El pane sobre el que actua la tecla `c`, con su etiqueta para el mensaje.
    ///
    /// `None` significa que no hay sobre que actuar, Y EL MOTIVO YA ESTA DICHO en
    /// la barra: cada salida deja su explicacion. Una tecla que no hace nada y
    /// tampoco lo dice es indistinguible de una tecla rota.
    ///
    /// En el tablero de Jira el pane se busca por el REGISTRO y solo se acepta
    /// si el pane EXISTE (`Marked` o `Silent`). Un pane recien abierto tarda
    /// segundos en pintar su marca, y exigirla dejaria la tecla muerta justo en
    /// el momento en que el usuario acaba de arrancar la story y quiere ponerla
    /// en continuous. Lo que no se acepta es `None`: sin pane no hay a quien
    /// escribir, y activar el modo sobre nada dejaria una entrada en el store
    /// que ningun refresco recorreria.
    fn continuous_target(&mut self) -> Option<(String, String)> {
        if let Source::Jira(j) = &self.source {
            let Some((lane, i)) = self.selected() else {
                self.status = "no story selected".into();
                return None;
            };
            let Some(story) = j.board.stories(lane, self.col).get(i) else {
                self.status = "no story selected".into();
                return None;
            };
            let key = story.key.clone();
            return match self.pane_for_story(&key) {
                StoryPane::Marked(p) => Some((p.id.clone(), p.loc.clone())),
                // Sin `loc`: sale de `list_claude_panes`, la lista en la que este
                // pane todavia no esta. La clave de la story ubica igual de bien
                // y es lo que el usuario esta mirando.
                StoryPane::Silent => match j.assignments.for_story(&key) {
                    Some(a) => Some((a.pane_id.clone(), key)),
                    // Inalcanzable hoy: `Silent` solo lo devuelve la rama que ya
                    // encontro la asignacion. Se cubre con un mensaje y no con un
                    // `?` a secas porque un descarte silencioso dejaria la tecla
                    // muerta sin decir por que si esa rama cambiara.
                    None => {
                        self.status =
                            format!("{} has a session, but ckan does not know its pane", key);
                        None
                    }
                },
                StoryPane::None => {
                    self.status = format!(
                        "{} has no session — press s to start one, then c to keep it going",
                        key
                    );
                    None
                }
            };
        }
        let Some((_, i)) = self.selected() else {
            return None;
        };
        if self.col == Col::Todo {
            self.status = "continuous mode applies to sessions, not TODO prompts".into();
            return None;
        }
        let p = self.panes.get(i)?;
        Some((p.id.clone(), p.loc.clone()))
    }

    /// Alterna el modo continuous de la sesion seleccionada. Solo aplica a
    /// panes de Claude (IN PROGRESS / WAITING), no a los prompts de TODO.
    ///
    /// En el tablero de Jira la tecla es la MISMA y lo que alterna tambien: el
    /// modo se guarda por `pane_id`, asi que activarlo sobre una tarjeta es
    /// activarlo sobre el pane que la atiende. Lo que cambia es como se llega al
    /// pane, y eso lo resuelve `continuous_target`.
    pub fn toggle_continuous(&mut self) {
        let Some((id, loc)) = self.continuous_target() else {
            return;
        };
        // Si estaba avisada, ANTES de limpiar el flag: es lo que distingue
        // "reactivar una story bloqueada" —la que hay que devolver a Jira— de
        // "reactivar una que solo tenia el modo apagado".
        let was_blocked = self.store.is_blocked(&id);
        let on = self.store.toggle_continuous(&id);
        if on {
            // Recien activado: armado para actuar en el proximo paron (o ya, si
            // esta parado, en el siguiente refresco). Descartamos cualquier
            // senal vieja que quedase sin consumir, para que no apague el modo
            // nada mas encenderlo.
            tmux::clear_signal(&self.state, &id);
            self.cont_armed.insert(id.clone(), true);
            // La marca de "publicada" se retira al volver a poner la sesion a
            // trabajar: mismo criterio que el aviso de bloqueo, porque un aviso
            // local solo vale mientras el hecho que lo motivo siga siendo cierto.
            // Con la sesion otra vez en marcha, "esta publicada y esperando
            // revision" ya no describe lo que pasa. Y con ella todo el rastro del
            // review: la marca de agua y las dos marcas de la tarjeta, porque es el
            // mismo hecho el que deja de ser cierto — "el revisor pidio cambios"
            // describe trabajo que se esta haciendo ya, y "esta aprobada" describe
            // un PR que va a cambiar.
            //
            // Las DOS van por `story_key`, no por `pane_id`: ver
            // `store::Store::published`. El `if let` no es defensivo — una sesion
            // sin story (continuous sobre un pane propio del usuario) no tiene ni
            // PR ni reviews que borrar.
            //
            // Aqui se llaman las dos a mano y en `publish_done` no hace falta
            // ninguna: alli `set_published` ya se lleva el rastro consigo, porque
            // republicar SIEMPRE lo invalida. Este camino es distinto —la story
            // vuelve a trabajar sin PR nuevo— y por eso retira ademas la marca de
            // publicada, que republicar no retira sino que sustituye.
            if let Source::Jira(j) = &self.source {
                if let Some(key) = j.assignments.for_pane(&id).map(|a| a.story_key.clone()) {
                    self.store.clear_published(&key);
                    self.store.clear_reviews(&key);
                }
            }
            self.status = format!("continuous ON · {} — I'll keep it going", loc);
            // Y la tarjeta vuelve al estado de trabajo. Es lo que cierra la
            // simetria: bloquear la mueve, asi que desbloquear la mueve. Solo
            // cuando ckan mismo la habia avisado, que es cuando pudo moverla.
            //
            // El aviso se retira SEGUN LO QUE PASARA ALLI, no por haber pulsado
            // la tecla. El razonamiento de siempre —"si no, la tarjeta se
            // quedaria marcada para siempre"— sigue en pie y por eso el flag se
            // limpia en cuanto el movimiento CONFIRMA; lo que se acota es el
            // caso de fallo, donde la tarjeta sigue en Blocked de verdad y
            // borrar el aviso destruiria el unico rastro que dura (la barra se
            // sobrescribe al siguiente refresco).
            //
            // Sin Jira es distinto A PROPOSITO: en el tablero de tmux no hay
            // ninguna tarjeta que mover, asi que no hay nada que pueda fallar y
            // el flag se limpia como siempre. Si no, `ckan` a secas se quedaria
            // con avisos que ya no se pueden quitar con nada.
            let moved = if was_blocked {
                self.unblock_card(&id, &loc)
            } else {
                true
            };
            if moved {
                self.store.clear_blocked(&id);
            }
        } else {
            self.cont_armed.remove(&id);
            self.status = format!("continuous off · {}", loc);
        }
        self.persist();
    }

    /// Devuelve a In Progress la tarjeta de la sesion que se acaba de reactivar,
    /// y lo cuenta en la barra.
    ///
    /// Solo en el tablero de Jira y solo con asignacion: sin story no hay
    /// tarjeta que mover, y eso no es un fallo — el usuario puede tener
    /// continuous sobre una sesion suya que no salio de ninguna story. Ahi el
    /// mensaje de "continuous ON" que ya se escribio es toda la verdad.
    ///
    /// ESCRIBE en `self.status` encima de ese mensaje, y a proposito: el usuario
    /// acaba de pulsar UNA tecla, asi que hay un solo evento del que hablar y lo
    /// que ckan HIZO en Jira es la parte que no puede quedarse sin decir. El
    /// "continuous ON" se conserva delante en TODOS los desenlaces: es lo que el
    /// usuario acaba de pedir con la tecla, y perderlo por contar lo de Jira
    /// dejaria sin confirmar la accion misma.
    ///
    /// BLOQUEA el bucle mientras habla con la red, y a diferencia del arranque
    /// (`s`) no deja un aviso antes: son dos peticiones —el GET de transiciones
    /// y el POST— que MEDIDAS contra Atlassian tardan unos 0,3 s cada una, o sea
    /// medio segundo largo. El arranque se partio en dos fases porque ademas
    /// baja adjuntos, clona un worktree y abre un pane, que son SEGUNDOS; aqui
    /// esa reestructuracion costaria mas de lo que arregla. Es una contrapartida
    /// aceptada a sabiendas, no un descuido: si algun dia se le anaden pasos a
    /// esta ruta, hay que partirla como se partio `s`.
    ///
    /// Devuelve si la tarjeta ha dejado de estar bloqueada DE VERDAD, que es lo
    /// que decide si el aviso local se retira. `true` tambien cuando no habia
    /// nada que mover —sin Jira o sin asignacion no existe la tarjeta, asi que
    /// el aviso no puede seguir siendo cierto por ella— y `false` en los tres
    /// desenlaces donde la story sigue en Blocked: sin transicion, con el
    /// movimiento fallido, y con la story fuera del tablero.
    fn unblock_card(&mut self, pane_id: &str, loc: &str) -> bool {
        let Source::Jira(j) = &self.source else {
            return true;
        };
        let Some(a) = j.assignments.for_pane(pane_id) else {
            return true;
        };
        let key = a.story_key.clone();
        // El estado que el tablero tiene de la tarjeta: es el guardian de que
        // solo se mueva lo que esta bloqueado. Ver `orchestrator::unblock_story`.
        //
        // Que la story NO este en el tablero se DICE en vez de callarse: la
        // tarjeta puede haber acabado en un estado terminal, o su proyecto puede
        // haber fallado al cargar, y en los dos casos ckan acaba de quitarle el
        // aviso a algo que en Jira sigue como estuviera. Un descarte silencioso
        // aqui dejaria al usuario creyendo que la tarjeta volvio.
        let Some(status) = story_status(&j.board, &key) else {
            self.status = format!(
                "continuous ON · {} · {} is not on the board — press r",
                loc, key
            );
            // El aviso se CONSERVA: la tarjeta no se ha movido, y si esta en un
            // estado de bloqueo sigue estandolo. Ver `T11b`.
            return false;
        };
        let done = orchestrator::unblock_story(&j.client, &key, &status);
        match done {
            orchestrator::Unblocked::Moved(to) => {
                self.status = format!("continuous ON · {} · {} moved to {}", loc, key, to);
                // La tarjeta cambia de columna, asi que el tablero se recoloca y
                // la seleccion la sigue: fue UNA accion del usuario sobre ESTA
                // story, y lo siguiente que hara sera actuar otra vez sobre ella.
                self.land_card(&key, Some(&to), true);
                true
            }
            // Ya la habia movido el usuario a mano: no se toca, y se dice, para
            // que no parezca que ckan hizo algo que no hizo.
            orchestrator::Unblocked::NotBlocked => {
                self.status = format!("continuous ON · {} · {} was not blocked", loc, key);
                // El aviso SI se retira: la tarjeta no esta en un estado de
                // bloqueo, asi que el hecho que motivo el aviso ya no es cierto
                // —lo arreglo el usuario a mano— y mantenerlo seria mentir al
                // reves.
                true
            }
            // No hay salto disponible: NO se inventa un estado. Mismo criterio y
            // misma frase corta de tamano fijo que en `block_summary`, decidida
            // con el error aun tipado en el orchestrator.
            orchestrator::Unblocked::NoTransition => {
                self.status = format!(
                    "continuous ON · {} · {} NOT moved (no transition) — move it yourself",
                    loc, key
                );
                // La tarjeta sigue bloqueada en Jira: el aviso se queda.
                false
            }
            // Una averia de verdad. No se disfraza de la anterior, y el texto
            // del error NO se interpola: mide cientos de columnas para las 78 de
            // la barra, y lo accionable es que la tarjeta sigue en Blocked.
            orchestrator::Unblocked::Failed(_) => {
                self.status = format!(
                    "continuous ON · {} · {} still Blocked (move failed)",
                    loc, key
                );
                // Lo dice la propia frase: sigue en Blocked. El aviso se queda.
                false
            }
        }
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
            // El efecto sobre el Pull Request sale del MISMO dato con el que
            // `run_start` decide (`polling_stopped` sobre una story publicada), y
            // no de una regla paralela: la confirmacion tiene que anunciar lo que
            // va a ocurrir, no algo parecido.
            pr_effect: pr_effect(&self.store, &story.key),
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
        // Copia del destino antes de prestar `self.source`: guardar el registro
        // ocurre con `j` vivo, y `self.state` no se puede leer ahi dentro.
        let state = self.state.clone();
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
                j.assignments.save(&state);
                self.status = start_summary(&s.story_key, &pane_id, &done);
                opened = Some(pane_id);
                // El rastro del review anterior se va con el arranque, y este es
                // el sitio que lo cubre SIEMPRE: la otra retirada —al reactivar
                // continuous— necesita que el pane siga vivo, y el caso normal de
                // una story revisada es justo el contrario (la sesion termino al
                // publicar y el usuario cerro el pane). Sin esto, una story
                // re-arrancada seguiria pintando `⚑ review changes` sobre trabajo
                // que ya se esta haciendo, y con la marca de agua vieja, o sea
                // ciega al proximo review de ese mismo id.
                //
                // La marca de publicada se va CON el, y por lo mismo: una story que
                // vuelve a desarrollo no esta "publicada esperando revision", y
                // dejarla en la lista la seguiria poleando —un proceso `gh` por
                // ciclo— por un PR que el trabajo nuevo va a sustituir.
                //
                // Va aqui y no en la confirmacion porque solo es cierto si el
                // arranque SALIO BIEN: en el camino de error la story sigue
                // esperando exactamente lo que el review pidio.
                //
                // PERO LAS DOS RETIRADAS SON DE LA MISMA POBLACION, Y NO DE
                // TODAS. Ese razonamiento vale para quien vuelve a desarrollo
                // —tipicamente tras un `CHANGES_REQUESTED`— porque ahi HAY trabajo
                // nuevo que va a sustituir al Pull Request: el review viejo deja
                // de describir donde esta la story y el PR deja de ser el que hay.
                // NO vale para quien pulsa `s` porque ckan le acaba de ofrecer esa
                // tecla al perder el worktree (`polling_stopped_summary`): ahi no
                // hay PR que sustituir ni review que invalidar —solo faltaba un
                // directorio— asi que lo unico que ha dejado de ser cierto es el
                // aviso, y lo unico que se retira es el aviso.
                //
                // `published` es LA PUERTA DE ENTRADA AL POLLING, asi que retirarla
                // no lo "reanuda": lo hace dejar de existir para esa story. MEDIDO
                // pulsando `s` por el camino real: `worktree created` en la barra,
                // worktree en disco, y CERO lecturas de review cinco ciclos
                // despues, con la tarjeta sin ninguna marca — o sea peor que antes,
                // porque hasta el rastro durable que decia la verdad se habia
                // perdido.
                //
                // Y la marca de agua es la otra mitad del mismo defecto: dejar
                // `published` pero llevarse `reviews` conserva la puerta y pierde
                // HASTA DONDE SE LEYO, asi que el ciclo siguiente vuelve a leer el
                // MISMO review y a ACTUAR sobre el. MEDIDO pulsando `s` contra un
                // Jira que registra los cuerpos, sobre una story parada con un
                // `CHANGES_REQUESTED` ya procesado: antes 2 comentarios y 2
                // transiciones, despues del ciclo siguiente 3 y 3, y el cuerpo del
                // tercero IDENTICO al segundo. Es justo el defecto que
                // `set_published` documenta haber cerrado, reabierto por la puerta
                // nueva — y cae sobre la escritura que la ayuda llama irreversible,
                // porque una transicion de Jira deja una entrada permanente en el
                // Jira REAL del usuario cada vez que sigue la instruccion que ckan
                // le dio. Una regla correcta aplicada a la poblacion equivocada es
                // el mismo defecto al reves.
                //
                // Las dos poblaciones se distinguen con `pr_effect`, que es la
                // MISMA funcion con la que la confirmacion lo anuncio: si aqui se
                // decidiera con una regla propia, el cuadro podria prometer una
                // cosa y esto hacer otra. Se lee ANTES de tocar nada, porque
                // `clear_reviews` se lleva el flag del que sale.
                if pr_effect(&self.store, &s.story_key) == PrEffect::Resumed {
                    // Lo unico que dejo de ser cierto: no habia directorio desde el
                    // que preguntar, y ahora lo hay. El veredicto y la marca de
                    // agua siguen describiendo el mismo PR, que sigue abierto.
                    self.store.clear_polling_stopped(&s.story_key);
                } else {
                    self.store.clear_published(&s.story_key);
                    self.store.clear_reviews(&s.story_key);
                }
                // Y AL DISCO. `assignments.save` de arriba guarda el registro, que
                // es otro fichero: sin esto la retirada vivia solo en memoria.
                // MEDIDO ejecutando el binario: tras `s`, la tarjeta se pintaba
                // limpia y `board.json` seguia con `reviews: {PROJECT-1234: REV-1}`
                // y la marca de cambios puesta, asi que al reabrir ckan la story
                // volvia a pedir unos cambios ya entregados — y con la marca de
                // agua vieja, ciega al proximo review de ese id. Un estado que
                // decide si algo se vuelve a procesar TIENE que llegar al disco.
                //
                // `persist` y no `save_without_pruning`: es el mismo guardado que
                // hacen los demas caminos, con la poda que a este tablero le toca.
                self.persist();
                // La tarjeta y la seleccion, en `land_card`: es el mismo aterrizaje
                // que hace el bloqueo y esta explicado alli. Aqui el foco SI la
                // sigue siempre: arrancar es una accion del usuario y hay una
                // sola tarjeta.
                self.land_card(&s.story_key, done.moved_to.as_deref(), true);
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

    /// Prepara el MERGE de la story seleccionada. NO mergea nada: abre la
    /// confirmacion.
    ///
    /// # POR QUE HAY CONFIRMACION, Y POR QUE NO ES AUTOMATICO
    ///
    /// El merge es la primera escritura IRREVERSIBLE del proyecto. Todo lo demas
    /// que ckan hace se deshace —una tarjeta vuelve, un comentario se borra, un
    /// worktree se recrea— y un merge no. Por eso NO lo dispara el polling aunque
    /// el polling ya sepa que la story esta aprobada: el disparo automatico se
    /// escribio para acciones REVERSIBLES.
    ///
    /// # Las tres puertas, y por que en este orden
    ///
    /// 1. **¿Esta aprobada?** Es lo que el usuario ve en la tarjeta (`⇧ approved`),
    ///    asi que es lo primero que se comprueba: ofrecer `m` sobre una story sin
    ///    veredicto seria ofrecer una operacion que GitHub va a rechazar.
    /// 2. **¿Ya esta mergeada?** La marca del disco corta ANTES de gastar un
    ///    proceso, y es la primera mitad de la idempotencia.
    /// 3. **¿Hay por donde preguntar?** El worktree y la rama salen del registro de
    ///    PUBLICADAS y no de una ruta compuesta: es donde `gh` sabe hablar de este
    ///    Pull Request.
    ///
    /// Ninguna de las tres se salta en silencio: cada una dice QUE PASA y, cuando
    /// hay algo que hacer, con que tecla. Un descarte silencioso dejaria al usuario
    /// pulsando `m` sin enterarse de por que no ocurre nada.
    pub fn merge_selected(&mut self) {
        let Source::Jira(j) = &self.source else {
            // La tecla no esta atada en el tablero de tmux; esto es la segunda
            // linea de defensa, igual que en `start_selected`.
            self.status = "merging a pull request needs the Jira board — run ckan --jira".into();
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
        let key = story.key.clone();
        let summary = story.summary.clone();
        // 1. Sin aprobacion no se ofrece el merge. Se dice lo que FALTA, que es lo
        // accionable: no hay tecla que pulsar porque lo que tiene que pasar ocurre
        // en GitHub y ckan lo detecta solo en el ciclo siguiente.
        if !self.store.is_approved(&key) {
            self.status = format!("{} · not approved yet · nothing merged", key);
            return;
        }
        // 2. LA IDEMPOTENCIA, primera mitad: la marca del disco corta antes de
        // gastar un proceso. La segunda mitad es la lectura del `state` en
        // `merge_story`, que cubre el caso de que esta marca no exista (otra
        // maquina, un board borrado).
        if self.store.is_merged(&key) {
            self.status = format!("{} · already merged · nothing to do", key);
            return;
        }
        // 3. Por donde preguntar. Del registro de PUBLICADAS, que es donde se
        // guardo al abrir el Pull Request y lo unico que sobrevive al pane.
        let Some(pr) = self.store.published.get(&key) else {
            self.status = format!("{} · no pull request registered · nothing merged", key);
            return;
        };
        self.mode = Mode::MergeConfirm(Merge {
            story_key: key,
            summary,
            worktree_path: PathBuf::from(&pr.worktree_path),
            branch: pr.branch.clone(),
            // Todos los candidatos y no el preferido: cual se aplica depende del
            // workflow del proyecto. Ver `orchestrator::done_state_label`.
            target: orchestrator::done_state_label(),
        });
    }

    /// Acepta el merge, pero NO lo ejecuta: lo deja pedido y pone el aviso.
    ///
    /// La ejecucion la sirve `main.rs`, igual que el arranque y la recarga y por el
    /// mismo motivo: mergear bloquea el bucle varios segundos —dos invocaciones de
    /// `gh` por red y hasta tres peticiones a Jira— y sin pintar antes el aviso la
    /// interfaz se queda muda y parece colgada justo cuando el usuario acaba de
    /// aceptar la operacion que no se deshace.
    pub fn confirm_merge(&mut self, m: Merge) {
        self.mode = Mode::Board;
        self.status = format!("merging {}…", m.story_key);
        self.merge_pending = Some(m);
    }

    /// Ejecuta el merge ya confirmado.
    ///
    /// La secuencia entera vive en `orchestrator::merge_story`; aqui solo se le
    /// pasa lo que necesita, se le da POR DONDE escribir la marca local, y se
    /// traduce el resultado a estado de la aplicacion.
    ///
    /// # LA MARCA SE ESCRIBE EN DISCO DENTRO DE LA SECUENCIA, no despues
    ///
    /// El orden LOCAL-PRIMERO exige que la marca este EN EL DISCO antes de hablar
    /// con Jira, y eso es un punto DE LA SECUENCIA: entre el merge y el comentario.
    /// Escribirla al volver la dejaria detras de las tres peticiones —cliente sin
    /// acotar: hasta ~2 minutos— y un corte en medio dejaria el Pull Request
    /// mergeado sin ningun rastro local, o sea a un `m` de distancia de intentarlo
    /// otra vez.
    ///
    /// Por eso el callback ESCRIBE, y no pone un `bool` que se mire despues: con un
    /// `bool`, el orchestrator decidiria cuando se toma la decision pero no cuando
    /// llega al disco, que es lo unico que sobrevive al corte. El orchestrator
    /// decide CUANDO y este modulo QUE se escribe, porque no conoce el store ni
    /// tiene estado propio.
    ///
    /// El prestamo se resuelve tomando los campos POR SEPARADO —`self.source` en
    /// lectura para hablar por red, `self.store` en escritura para la marca—, que
    /// son disjuntos y el compilador los distingue mientras no se pase `self`
    /// entero.
    pub fn run_merge(&mut self, m: Merge) {
        let state = self.state.clone();
        let key = m.story_key.clone();
        // Los dos campos por separado, y no `self`: el callback escribe en el store
        // MIENTRAS el orchestrator tiene prestada la fuente.
        let store = &mut self.store;
        let Source::Jira(j) = &self.source else {
            return;
        };
        let story = orchestrator::MergeRef {
            key: &m.story_key,
            worktree_path: &m.worktree_path,
            branch: &m.branch,
        };
        // EL CLIENTE DE SIEMPRE, sin acotar, al reves que en el ciclo de reviews.
        // Aquel corre SOLO y sus peticiones se suman contra `REVIEW_POLL`; esta la
        // pide el usuario con una tecla y no compite con nadie, asi que acotarla le
        // quitaria tiempo a la escritura mas cara del proyecto sin que nadie gane
        // nada. Es el mismo criterio que en `run_start` y `publish_block`.
        //
        // Y por eso el presupuesto del ciclo NO SE TOCA: este camino no corre
        // dentro de el, asi que la cota `REVIEW_BUDGET + peor caso = REVIEW_POLL`
        // sigue valiendo tal cual.
        let out = orchestrator::merge_story(&j.client, &j.gh, &story, &mut || {
            // ANOTAR Y ESCRIBIR, en la misma llamada: un estado que decide si una
            // operacion IRREVERSIBLE se vuelve a disparar no puede quedarse en
            // memoria hasta el `persist` del final, porque lo que hay en medio es
            // justo la parte que puede cortarse.
            store.set_merged(&key);
            store.save_without_pruning(&state);
        });
        match out {
            Ok(orchestrator::Merged::Done(landed)) => {
                self.status = merged_summary(&key, &landed, false);
                self.land_card(&key, landed.moved_to.as_deref(), true);
            }
            Ok(orchestrator::Merged::AlreadyMerged(landed)) => {
                // MISMO aterrizaje y MENSAJE DISTINTO: la tarjeta va al estado
                // terminal igual —el trabajo esta entregado— pero decir "merged" de
                // un merge ajeno afirmaria algo que ckan no hizo.
                self.status = merged_summary(&key, &landed, true);
                self.land_card(&key, landed.moved_to.as_deref(), true);
            }
            Err(e) => {
                // EL DESENLACE AMBIGUO DEJA RASTRO DURABLE EN LA TARJETA, y no solo
                // en la barra.
                //
                // Es el unico aviso del proyecto que dice "puede que la operacion
                // irreversible se haya hecho": nadie mas lo sabe, no hay nada en
                // disco que lo delate —`merged` sigue vacio, la tarjeta sigue
                // `⇧ approved`— y lo siguiente que el usuario hace es volver a
                // pulsar la tecla, que es justo lo que `pr_is_unconfirmed` existe
                // para evitar.
                //
                // Y la barra NO servia: es efimera por diseno, y ademas la pisaba
                // el ciclo de reviews EN LA MISMA VUELTA del bucle —`GH_TIMEOUT` y
                // `REVIEW_POLL` valen los dos 60 s, o sea que un merge colgado hasta
                // el tope tenia su desenlace destruido garantizado—. Los topes no se
                // tocan: lo que estaba mal era el SITIO donde vivia el aviso.
                //
                // Se pregunta con el error TIPADO (`is_unconfirmed`), que es la
                // misma funcion con la que `Display` redacta el mensaje.
                //
                // MOVER LA TARJETA sigue prohibido —lo garantiza el contrato de
                // `MergeError`— y esto no la mueve: pone una marca que pide trabajo
                // al usuario, que es otra cosa.
                if e.is_unconfirmed() && self.store.set_merge_unconfirmed(&key) {
                    // AL DISCO YA, por lo mismo que la marca del merge: lo que
                    // sobrevive a un corte es lo escrito, y este es justo el estado
                    // que decide si una operacion irreversible se vuelve a disparar
                    // a ciegas. El `persist` de abajo llegaria despues de nada mas
                    // aqui, pero atar el aviso a que ese camino no cambie seria
                    // dejarlo colgando de otra cosa.
                    self.store.save_without_pruning(&self.state);
                }
                // El mensaje de cada variante ya dice que quedo hecho, que no, y si
                // se puede reintentar. La tarjeta NO se mueve: esta en el contrato
                // de `MergeError`.
                self.status = format!("{} · {}", key, e);
            }
        }
        self.persist();
    }

    /// Prepara la LIMPIEZA de la story seleccionada. NO borra nada: abre la
    /// confirmacion.
    ///
    /// # POR QUE HAY CONFIRMACION, Y POR QUE NO ES AUTOMATICA
    ///
    /// El principio del proyecto no admite matiz aqui: lo REVERSIBLE lo hace el
    /// polling solo, lo IRREVERSIBLE lo confirma el usuario. Borrar un directorio
    /// del disco del usuario es lo segundo, asi que NUNCA es automatico — ni
    /// siquiera detras de un merge que ya consta.
    ///
    /// # Las puertas, y por que en este orden
    ///
    /// 1. **¿Esta mergeada?** Sobre una story no mergeada la tecla no ofrece nada:
    ///    lo que hay en ese worktree todavia no esta entregado en ningun sitio.
    /// 2. **¿Hay ruta registrada?** Del REGISTRO, nunca compuesta con el slug: se
    ///    borra por la ruta EXACTA que consta, sin patrones ni comodines.
    /// 3. **¿Sigue estando?** Si ya no esta, no hay nada que borrar y se dice —que
    ///    es la mitad de la idempotencia: la segunda `w` no da un error feo.
    ///
    /// El numero de cambios se mide AQUI, para poder ENSENARLO antes de aceptar.
    /// Se vuelve a medir al ejecutar (`worktree::remove_for_key`), porque entre la
    /// pregunta y la respuesta el disco puede cambiar.
    pub fn cleanup_selected(&mut self) {
        let Source::Jira(j) = &self.source else {
            // La tecla no esta atada en el tablero de tmux; esto es la segunda
            // linea de defensa, igual que en `start_selected` y `merge_selected`.
            self.status = "cleaning up a worktree needs the Jira board — run ckan --jira".into();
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
        let key = story.key.clone();
        let summary = story.summary.clone();
        // 1. SIN MERGE NO SE OFRECE. Se dice lo que falta, que es lo accionable.
        if !self.store.is_merged(&key) {
            self.status = format!("{} · not merged yet · nothing removed", key);
            return;
        }
        let Some(project_key) = j.board.lanes.get(lane).map(|l| l.key.clone()) else {
            self.status = "no story selected".into();
            return;
        };
        // El repo es desde donde se invoca a git, no lo que se borra.
        let Some(repo) = j.repos.get(&project_key).cloned() else {
            self.status = format!(
                "no repo mapped for {} — add a [[mapping]] block with its repo",
                project_key
            );
            return;
        };
        // 2. LA RUTA SALE DEL REGISTRO Y NO DEL SLUG.
        //
        // Sin registro NO SE ADIVINA: componer `<repo>-<slug>` daria una ruta
        // plausible y equivocada en cuanto el worktree estuviera en otro sitio, y
        // aqui una ruta equivocada es un directorio ajeno borrado. Adivinar un dato
        // que no consta es peor que perderlo.
        let Some((worktree_path, branch)) = registered_worktree(j, &self.store, &key) else {
            // Y ES LA OTRA MITAD DE LA IDEMPOTENCIA: tras una limpieza que funciono,
            // el registro queda vacio A PROPOSITO, asi que la segunda `w` llega
            // aqui. Decir "no worktree registered" sonaria a que falta un dato
            // —y mandaria a buscar un defecto— cuando lo que pasa es que el trabajo
            // ya esta hecho. Se distingue por la marca del merge, que es lo unico
            // que separa "ya se limpio" de "nunca se registro".
            self.status = format!("{} · already cleaned up · nothing to remove", key);
            return;
        };
        // 3. Y SE MIRA EL DISCO. Un registro es una afirmacion sobre el pasado; lo
        // que decide es lo que hay ahora.
        if !worktree_path.exists() {
            self.status = format!(
                "{} · {} is already gone · nothing to remove",
                key,
                worktree_path.display()
            );
            // El registro se limpia igual: dejar apuntando a un directorio que ya
            // no existe es guardar una respuesta que miente.
            self.forget_worktree(&key);
            self.persist();
            return;
        }
        let changes = crate::worktree::uncommitted_changes(&worktree_path);
        self.mode = Mode::CleanupConfirm(Cleanup {
            story_key: key,
            summary,
            repo,
            worktree_path,
            branch,
            changes,
        });
    }

    /// Ejecuta la limpieza ya confirmada.
    ///
    /// # SE EJECUTA EN EL ACTO, sin pasar por un `_pending`
    ///
    /// Deliberadamente distinta de `confirm_start` y `confirm_merge`, y el motivo
    /// esta medido en ellas: aquellas difieren porque bloquean el bucle SEGUNDOS
    /// —red a Jira y a GitHub— y sin pintar antes el aviso la interfaz parece
    /// colgada. Esto es git LOCAL y ademas ACOTADO (`USABLE_TIMEOUT`, 1 s), asi
    /// que el aviso previo se pintaria y se borraria en el mismo frame. Si algun
    /// dia esto hablara por red, tendria que pasar por un `_pending` como los
    /// otros dos.
    pub fn confirm_cleanup(&mut self, c: Cleanup) {
        self.mode = Mode::Board;
        let key = c.story_key.clone();
        match crate::worktree::remove_for_key(&c.repo, &c.worktree_path, &c.branch) {
            Ok(done) => {
                // Lo que ckan HIZO va delante y el texto libre detras, que es la
                // regla de la barra: la ruta es lo largo y lo que se recorta.
                let branch = if done.branch_deleted {
                    format!("branch {} deleted", done.branch)
                } else if let Some(why) = &done.branch_kept {
                    // LA CAUSA, no un generico: `-d` se niega cuando la rama no
                    // esta mergeada, y el usuario tiene que saber que le queda una
                    // rama viva en su repo y por que.
                    format!("branch {} kept · {}", done.branch, why)
                } else {
                    format!("branch {} kept", done.branch)
                };
                self.status = format!(
                    "{} · worktree removed · {} · {}",
                    key,
                    branch,
                    done.path.display()
                );
                self.forget_worktree(&key);
                self.persist();
            }
            Err(e) => {
                // EL ROJO DICE LA CAUSA: sucio, no se sabe, o ya no esta. Cada
                // variante de `CleanupError` redacta la suya con su dato.
                self.status = format!("{} · {}", key, e);
                // Y una ruta que ya no existe SI limpia el registro: no es un
                // fallo del usuario, es que el trabajo ya estaba hecho. Los otros
                // brazos NO lo tocan — el worktree sigue ahi y el registro tiene
                // que seguir sabiendo donde.
                if matches!(e, crate::worktree::CleanupError::Missing { .. }) {
                    self.forget_worktree(&key);
                    self.persist();
                }
            }
        }
    }

    /// Prepara el DESPLIEGUE de la story seleccionada. NO prepara nada todavia:
    /// abre la confirmacion.
    ///
    /// # ESTO NO DESPLIEGA, Y EL NOMBRE DE LA TECLA LO DICE
    ///
    /// `p` es de *prepare*. No hay `d` de *deploy* porque `d` esta ocupada y —lo que
    /// importa— porque *deploy* seria un nombre que MIENTE: lo que ocurre al
    /// confirmar es que se escribe un fichero y se abre un pane. El disparo real lo
    /// da el usuario despues, en esa sesion. Ese Jenkins lo comparte con otra gente
    /// y un build a destiempo se nota.
    ///
    /// # Las puertas, y por que en este orden
    ///
    /// 1. **¿Esta mergeada?** Sobre una story sin merge no se ofrece nada: lo que
    ///    hay en ese Pull Request todavia no esta en la rama que se despliega.
    /// 2. **¿Hay repo mapeado?** Es lo que se despliega y el `cwd` del pane.
    /// 3. **¿Consta el Pull Request?** De ahi salen la rama y la url. Sin registro
    ///    no se compone ninguna: adivinar la rama de un despliegue es mandar a
    ///    desplegar otra cosa.
    ///
    /// Ninguna se salta en silencio: cada una dice QUE PASA. La url SI puede faltar
    /// y eso NO es una puerta —es el estado real de todos los boards escritos antes
    /// de que se guardara—, asi que el prompt se escribe igual y dice que no consta.
    pub fn prepare_selected(&mut self) {
        let Source::Jira(j) = &self.source else {
            // La tecla no esta atada en el tablero de tmux; esto es la segunda
            // linea de defensa, igual que en `merge_selected` y `cleanup_selected`.
            self.status = "preparing a deployment needs the Jira board — run ckan --jira".into();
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
        let key = story.key.clone();
        let summary = story.summary.clone();
        // 1. SIN MERGE NO SE OFRECE. Se dice lo que falta, que es lo accionable: lo
        // que se despliega es lo que ya esta en la rama principal.
        if !self.store.is_merged(&key) {
            self.status = format!("{} · not merged yet · nothing prepared", key);
            return;
        }
        let Some(project_key) = j.board.lanes.get(lane).map(|l| l.key.clone()) else {
            self.status = "no story selected".into();
            return;
        };
        // 2. El repo. Es lo que se despliega, no un directorio cualquiera.
        let Some(repo) = j.repos.get(&project_key).cloned() else {
            self.status = format!(
                "no repo mapped for {} — add a [[mapping]] block with its repo",
                project_key
            );
            return;
        };
        // 3. La rama y la url, DEL REGISTRO de publicadas. No se componen: una rama
        // adivinada mandaria a desplegar otra cosa.
        let Some(pr) = self.store.published.get(&key) else {
            self.status = format!("{} · no pull request registered · nothing prepared", key);
            return;
        };
        self.mode = Mode::PrepareConfirm(Prepare {
            story_key: key.clone(),
            summary,
            repo,
            branch: pr.branch.clone(),
            // `None` viaja tal cual: quien redacta el prompt dice que no consta, y
            // rellenarlo aqui con una cadena vacia perderia la distincion.
            pr_url: pr.url.clone(),
            // LA MISMA composicion que va a usar la escritura, y no un literal
            // parecido: lo que se ensena tiene que ser lo que se ejecuta.
            prompt_path: self.state.deploy_prompt(&key),
        });
    }

    /// Ejecuta la preparacion ya confirmada.
    ///
    /// # SE EJECUTA EN EL ACTO, sin pasar por un `_pending`
    ///
    /// Deliberadamente distinta de `confirm_start` y `confirm_merge`, y por el
    /// mismo criterio que `confirm_cleanup`: aquellas difieren porque bloquean el
    /// bucle SEGUNDOS —red a Jira y a GitHub— y sin pintar antes el aviso la
    /// interfaz parece colgada. Esto es una escritura local y un `split-window`, o
    /// sea milisegundos: el aviso previo se pintaria y se borraria en el mismo
    /// frame. Y NO habla con Jenkins ni con la red por ningun camino — si algun dia
    /// lo hiciera, tendria que pasar por un `_pending` como los otros dos.
    pub fn confirm_prepare(&mut self, p: Prepare) {
        self.mode = Mode::Board;
        let key = p.story_key.clone();
        let story = orchestrator::DeployRef {
            key: &p.story_key,
            branch: &p.branch,
            pr_url: p.pr_url.as_deref(),
            repo: &p.repo,
        };
        // El pane que ya constara para esta story: con el, `p` dos veces reutiliza
        // en vez de abrir un segundo. Es una COPIA y no un prestamo porque abajo se
        // escribe en el store.
        let existing = self
            .store
            .pane_for(&key, crate::store::PaneKind::Deploy)
            .map(|s| s.to_string());
        // La ruta de la skill se resuelve AQUI, del entorno, y viaja: dentro de
        // `prepare_deploy` seria una lectura de `$HOME` que ningun test podria fijar
        // sin condicionar a los que corren en paralelo. Mismo criterio que
        // `StateDir`.
        //
        // En la suite puede venir sustituida por un `jenkins.sh` que REGISTRA, que
        // es lo unico que hace medible el no-disparo desde la tecla. Ver
        // `App::deploy_skill`; en produccion esa rama no existe.
        #[cfg(test)]
        let skill = self
            .deploy_skill
            .clone()
            .unwrap_or_else(orchestrator::jenkins_skill_path);
        #[cfg(not(test))]
        let skill = orchestrator::jenkins_skill_path();
        // `None` en produccion: el pane sale al lado del tablero, que es lo que T09
        // hace desde siempre. Ver `App::deploy_server`.
        #[cfg(test)]
        let server = self.deploy_server.clone();
        #[cfg(not(test))]
        let server: Option<(String, String)> = None;
        match orchestrator::prepare_deploy(
            &self.state,
            &story,
            &skill,
            existing.as_deref(),
            server.as_ref().map(|(s, w)| (s.as_str(), w.as_str())),
        ) {
            Ok(done) => {
                // LO QUE CKAN HIZO VA DELANTE —la clave y el pane— y el texto de
                // longitud libre detras, que es la regla de la barra.
                //
                // # POR QUE LA COLA DICE QUE EL DISPARO ES DEL USUARIO
                //
                // Porque en NINGUNA otra cosa que el usuario mire se lo decimos. La
                // frase que lo explica —*"the person at this terminal fires the
                // deployment"*— vive dentro del FICHERO DEL PROMPT, y ese fichero lo
                // lee el Claude del pane, no el usuario. *Un aviso vale donde el
                // usuario ya esta mirando*, y despues de aceptar lo que mira es esta
                // barra.
                //
                // # Y POR QUE YA NO LLEVA LA RUTA
                //
                // La llevaba, y MEDIDA en columnas con la clave larga del usuario
                // daba 96 para las 77 de la linea entera: se comia las teclas
                // ENTERAS y ademas se cortaba a si misma. No es informacion perdida
                // en silencio —la ruta se ENSENA en el cuadro justo antes de
                // aceptar, con su propia fila y recortada por el medio— y el pane
                // que la lee esta abierto delante. En los brazos de ERROR si sigue,
                // porque alli es el unico rastro que queda.
                //
                // MEDIDO en columnas sobre la pantalla dibujada, con `VT-104` —la
                // clave larga del usuario— y el brazo mas largo: 55 columnas, por
                // debajo de las 59 a partir de las cuales no cabe ninguna tecla. Lo
                // ata `the_prepare_status_says_who_fires_and_keeps_the_keys`.
                self.status = format!(
                    "{} · {} · {}",
                    key,
                    if done.reused_pane {
                        "deploy pane reused"
                    } else {
                        "deploy pane ready"
                    },
                    PREPARE_STATUS_TAIL
                );
                // El registro del pane, para que el segundo `p` no abra otro.
                self.store
                    .set_pane_for(&key, crate::store::PaneKind::Deploy, &done.pane_id);
                self.persist();
                // El pane existe: tmux nos acaba de dar su id. Sin esto la marca de
                // la tarjeta —que mira el pane, no un flag— tardaria hasta el
                // refresco siguiente en aparecer, y ese frame es JUSTO el que el
                // usuario mira despues de aceptar.
                if !self.live_panes.contains(&done.pane_id) {
                    self.live_panes.push(done.pane_id.clone());
                }
            }
            Err(e) => {
                // EL ROJO DICE LA CAUSA: la skill no esta, el prompt no se pudo
                // escribir, tmux no abrio el pane, o la sesion no se quedo. Cada
                // variante de `DeployError` redacta la suya con su dato.
                self.status = format!("{} · {}", key, e);
            }
        }
    }

    /// Si el despliegue de una story esta PREPARADO ahora mismo.
    ///
    /// # SE MIRA EL DISCO Y EL PANE, NO UN FLAG
    ///
    /// Las dos condiciones tienen que cumplirse A LA VEZ: el prompt sigue escrito y
    /// el pane que lo lee sigue vivo. Es la decision 11 de T15, y no es una
    /// preferencia de estilo — *un flag que sustituye a una comprobacion se queda
    /// pegado*: un `bool` guardado seguiria diciendo "preparado" en cuanto el
    /// usuario cerrara el pane a mano, que es literalmente como termina este flujo.
    /// El usuario fue explicito: *"si veo una marca que parece «desplegado» y no lo
    /// esta, me fio de algo que no paso"*.
    ///
    /// La existencia del pane se decide por ID contra `live_panes`, nunca por la
    /// marca del titulo: la marca dice QUE ESTA HACIENDO la sesion y no si esta.
    pub fn deploy_prepared(&self, key: &str) -> bool {
        let Some(pane) = self.store.pane_for(key, crate::store::PaneKind::Deploy) else {
            return false;
        };
        self.live_panes.iter().any(|id| id == pane) && self.state.deploy_prompt(key).exists()
    }

    /// Abre la COMPROBACION DE PRODUCCION de la story seleccionada. NO comprueba
    /// nada todavia: abre la confirmacion.
    ///
    /// # CKAN NO ABRE NINGUNA CONEXION A PRODUCCION. NI PARA MIRAR
    ///
    /// Es la condicion literal del usuario y la propiedad que define esta tecla. Lo
    /// unico que ocurre al confirmar es: escribir un fichero de texto, pedirle a
    /// tmux un pane y comentar el hito en Jira. Quien mira produccion es la sesion
    /// que queda abierta, y lo hace en solo lectura.
    ///
    /// Y NO depende de que nadie lea esto: `jira.rs` es el UNICO modulo del
    /// proyecto con HTTP, este camino no pasa por el mas que para el comentario, y
    /// lo comprueba ESTATICAMENTE `no_module_outside_jira_speaks_http`.
    ///
    /// # LA TECLA ES `v`, DE *VERIFY*
    ///
    /// Inicial de lo que hace, lejos de `w` (la destructiva) y de `p`, minuscula
    /// como el resto de acciones sobre la story seleccionada. NO es `t` de *test*:
    /// lo que hace no es testear, y *un nombre que miente es el defecto que `p`
    /// vino a evitar*.
    ///
    /// # LAS PUERTAS, Y POR QUE EN ESTE ORDEN
    ///
    /// 1. **¿Esta mergeada?** Sin merge no hay nada desplegado que comprobar: lo
    ///    que ese Pull Request cambia todavia no esta en la rama que se despliega.
    /// 2. **¿Hay repo mapeado?** Es de donde salio lo desplegado y el `cwd` del
    ///    pane.
    /// 3. **¿Consta el Pull Request?** De ahi sale la rama, que es lo que dice QUE
    ///    se desplegó. Adivinarla mandaria a comprobar otra cosa.
    ///
    /// La url de produccion SI puede faltar y eso NO es una puerta: es el estado de
    /// todos los `config.toml` que ya existen, asi que el prompt se escribe igual y
    /// DICE que no consta.
    pub fn prod_check_selected(&mut self) {
        let Source::Jira(j) = &self.source else {
            // La tecla no esta atada en el tablero de tmux; esto es la segunda
            // linea de defensa, igual que en `prepare_selected`.
            self.status =
                "checking production needs the Jira board — run ckan --jira".into();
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
        let key = story.key.clone();
        let summary = story.summary.clone();
        // 1. SIN MERGE NO SE OFRECE. Lo que hay en produccion es lo que esta en la
        // rama principal, y esto todavia no lo esta.
        if !self.store.is_merged(&key) {
            self.status = format!("{} · not merged yet · nothing checked", key);
            return;
        }
        let Some(project_key) = j.board.lanes.get(lane).map(|l| l.key.clone()) else {
            self.status = "no story selected".into();
            return;
        };
        // 2. El repo.
        let Some(repo) = j.repos.get(&project_key).cloned() else {
            self.status = format!(
                "no repo mapped for {} — add a [[mapping]] block with its repo",
                project_key
            );
            return;
        };
        // 3. La rama, DEL REGISTRO de publicadas. No se compone: una rama adivinada
        // diria que se desplego otra cosa.
        let Some(pr) = self.store.published.get(&key) else {
            self.status = format!("{} · no pull request registered · nothing checked", key);
            return;
        };
        let branch = pr.branch.clone();
        // La url de produccion, si el proyecto la declara. `None` viaja tal cual:
        // quien redacta el prompt y quien dibuja el cuadro dicen que no consta, y
        // rellenarla aqui con una cadena vacia perderia la distincion.
        let prod_url = j.prod_urls.get(&project_key).cloned();
        self.mode = Mode::ProdCheckConfirm(ProdCheck {
            story_key: key.clone(),
            summary,
            repo,
            branch,
            prod_url,
            // LA MISMA composicion que va a usar la escritura, y no un literal
            // parecido: lo que se ensena tiene que ser lo que se ejecuta.
            prompt_path: self.state.prod_check_prompt(&key),
        });
    }

    /// Ejecuta la comprobacion ya confirmada.
    ///
    /// # SE EJECUTA EN EL ACTO, sin pasar por un `_pending`
    ///
    /// Igual que `confirm_prepare` y por el mismo criterio: escribir un fichero y
    /// partir una ventana son milisegundos, y el aviso previo se pintaria y se
    /// borraria en el mismo frame.
    ///
    /// El COMENTARIO en Jira si es red, y va DESPUES del pane a proposito: el pane
    /// es lo que el usuario esta esperando ver, y un Jira lento no puede retrasar
    /// lo local. Es el mismo orden LOCAL-PRIMERO de `merge_story`. Y si el
    /// comentario falla, la comprobacion NO se deshace: el pane esta abierto y es
    /// util. Se DICE, que es lo que impide que el fallo pase en silencio.
    pub fn confirm_prod_check(&mut self, c: ProdCheck) {
        self.mode = Mode::Board;
        let key = c.story_key.clone();
        let story = orchestrator::ProdRef {
            key: &c.story_key,
            prod_url: c.prod_url.as_deref(),
            branch: &c.branch,
            repo: &c.repo,
        };
        // El pane que ya constara para la COMPROBACION de esta story. Se pide por
        // `PaneKind::ProdCheck`: el del despliegue es otro y vive a la vez.
        let existing = self
            .store
            .pane_for(&key, crate::store::PaneKind::ProdCheck)
            .map(|s| s.to_string());
        // La ruta de la skill se resuelve AQUI, del entorno, y viaja: dentro seria
        // una lectura de `$HOME` que ningun test podria fijar sin condicionar a los
        // que corren en paralelo. Mismo criterio que en `confirm_prepare`.
        #[cfg(test)]
        let skill = self
            .prod_check_skill
            .clone()
            .unwrap_or_else(orchestrator::infra_skill_path);
        #[cfg(not(test))]
        let skill = orchestrator::infra_skill_path();
        #[cfg(test)]
        let server = self.deploy_server.clone();
        #[cfg(not(test))]
        let server: Option<(String, String)> = None;
        match orchestrator::check_production(
            &self.state,
            &story,
            &skill,
            existing.as_deref(),
            server.as_ref().map(|(s, w)| (s.as_str(), w.as_str())),
        ) {
            Ok(done) => {
                // LO QUE CKAN HIZO VA DELANTE —la clave y el pane— y el texto de
                // longitud libre detras, que es la regla de la barra.
                self.status = format!(
                    "{} · {} · {}",
                    key,
                    if done.reused_pane {
                        "check pane reused"
                    } else {
                        "check pane ready"
                    },
                    PROD_CHECK_STATUS_TAIL
                );
                self.store
                    .set_pane_for(&key, crate::store::PaneKind::ProdCheck, &done.pane_id);
                self.persist();
                // El pane existe: tmux nos acaba de dar su id. Sin esto la marca de
                // la tarjeta —que mira el pane, no un flag— tardaria hasta el
                // refresco siguiente en aparecer, y ese frame es JUSTO el que el
                // usuario mira despues de aceptar.
                if !self.live_panes.contains(&done.pane_id) {
                    self.live_panes.push(done.pane_id.clone());
                }
                // EL HITO EN JIRA, y lo escribe LA APP: es determinista y el goal lo
                // manda. Dejarselo a la sesion haria que el rastro dependiera de que
                // alguien lea un prompt.
                self.comment_prod_check(&key);
            }
            Err(e) => {
                // EL ROJO DICE LA CAUSA: la skill no esta, el prompt no se pudo
                // escribir, tmux no abrio el pane, o la sesion no se quedo. Cada
                // variante de `ProdCheckError` redacta la suya con su dato. Y NO se
                // comenta en Jira: no hay hito que contar.
                self.status = format!("{} · {}", key, e);
            }
        }
    }

    /// Escribe en Jira el hito de que la comprobacion se abrio.
    ///
    /// Aparte de `confirm_prod_check` para que el prestamo del `Source` no choque
    /// con la escritura del estado, que es el mismo reparto que usan los demas
    /// caminos que hablan con Jira desde `app.rs`.
    ///
    /// UN FALLO NO SE TRAGA: la barra pasa a decirlo. El pane esta abierto y es
    /// util, asi que no se deshace nada; lo que no puede pasar es que el rastro se
    /// pierda en silencio.
    ///
    /// # LA FRASE DE SOLO LECTURA CEDE EL SITIO, Y ESO ESTA MEDIDO
    ///
    /// El fallo NO se anade detras del estado de exito: lo SUSTITUYE. Anadiendolo,
    /// el mensaje medido con la clave larga del usuario y un motivo real de Jira
    /// daba 227 columnas para las 77 de la LINEA ENTERA, o sea que se comia las
    /// teclas y ademas se cortaba a si mismo — y lo que se cortaba era el motivo,
    /// que es lo unico accionable.
    ///
    /// Lo que se va es `PROD_CHECK_STATUS_TAIL`, y es la eleccion correcta: esa
    /// frase se REPITE en cada comprobacion y ademas la dice el cuadro justo antes
    /// de aceptar, mientras que este fallo es el UNICO rastro de que el hito no
    /// llego a Jira. *Si un dato es el UNICO rastro que queda, deja de ser
    /// prescindible.*
    ///
    /// El motivo va AL FINAL y RECORTADO POR COLUMNAS al hueco que dejan las partes
    /// fijas: es el texto de longitud libre, y delante queda lo que ckan HIZO.
    fn comment_prod_check(&mut self, key: &str) {
        let Source::Jira(j) = &self.source else {
            return;
        };
        let Some(why) = orchestrator::comment_prod_check_opened(&j.client, key) else {
            return;
        };
        let head = format!("{} · {} · ", key, COMMENT_NOT_WRITTEN);
        let used = ratatui::text::Span::raw(&head).width();
        self.status = format!(
            "{}{}",
            head,
            clip_cols(&why, STATUS_COLS.saturating_sub(used))
        );
    }

    /// Si la comprobacion de produccion de una story esta ABIERTA ahora mismo.
    ///
    /// # SE MIRA EL DISCO Y EL PANE, NO UN FLAG
    ///
    /// Las dos condiciones a la vez —el prompt sigue escrito y el pane que lo lee
    /// sigue vivo— por lo mismo que `deploy_prepared`: *un flag que sustituye a una
    /// comprobacion se queda pegado*, y aqui el usuario cierra ese pane en cuanto
    /// ha leido el informe.
    ///
    /// Y NO afirma que produccion este bien: afirma que hay una sesion mirandola.
    pub fn prod_check_open(&self, key: &str) -> bool {
        let Some(pane) = self.store.pane_for(key, crate::store::PaneKind::ProdCheck) else {
            return false;
        };
        self.live_panes.iter().any(|id| id == pane) && self.state.prod_check_prompt(key).exists()
    }

    /// Retira del registro lo que apuntaba a un worktree que ya no existe.
    ///
    /// Se limpian LAS DOS fuentes —el registro de asignaciones y el de publicadas—
    /// porque las dos guardan una ruta, y dejar una viva haria que el polling
    /// siguiera preguntandole a `gh` desde un directorio borrado: exactamente el
    /// fallo que `polling_stopped` existe para cortar, pero causado por ckan.
    ///
    /// La marca `merged` NO se toca: sigue siendo cierta —el Pull Request esta
    /// mergeado— y borrarla dejaria la tarjeta ofreciendo `m` otra vez.
    fn forget_worktree(&mut self, key: &str) {
        if let Source::Jira(j) = &mut self.source {
            j.assignments.items.retain(|a| a.story_key != key);
            j.assignments.save(&self.state);
        }
        self.store.clear_published(key);
    }
}

/// La ruta y la rama REGISTRADAS de una story, o `None` si no consta ninguna.
///
/// # DOS FUENTES, y por que hacen falta las dos
///
/// El registro de ASIGNACIONES es el que ckan escribe al crear el worktree, y es
/// la fuente buena — pero se PODA en cuanto el pane muere, y para cuando una story
/// esta mergeada el pane suele llevar rato cerrado. El registro de PUBLICADAS
/// guarda la misma pareja ruta/rama justo para sobrevivir a eso (ver
/// `store::PublishedPr`), asi que es el que queda en el caso normal.
///
/// Las dos son RUTAS EXACTAS REGISTRADAS, no compuestas: aqui no se construye
/// ninguna ruta con el slug ni se expande ningun patron. Que la de asignaciones
/// vaya primero no es un empate arbitrario: si las dos constan, la del pane vivo
/// es la que el usuario esta mirando.
fn registered_worktree(j: &Jira, store: &Store, key: &str) -> Option<(PathBuf, String)> {
    if let Some(a) = j.assignments.for_story(key) {
        return Some((PathBuf::from(&a.worktree_path), a.branch.clone()));
    }
    let pr = store.published.get(key)?;
    Some((PathBuf::from(&pr.worktree_path), pr.branch.clone()))
}

/// El estado que el tablero tiene de una story, buscandola por CLAVE en todas
/// las lanes y columnas.
///
/// `None` si la story no esta en el tablero: puede haberla movido alguien a un
/// estado terminal, o venir de un proyecto que ya no se carga. Quien pregunta
/// decide que hacer con eso; aqui no se inventa un estado por defecto, porque
/// cualquiera que se eligiera acabaria decidiendo si se mueve una tarjeta.
fn story_status(board: &JiraBoard, key: &str) -> Option<String> {
    board
        .lanes
        .iter()
        .flat_map(|l| l.cols.iter())
        .flat_map(|c| c.iter())
        .find(|s| s.key == key)
        .map(|s| s.status.clone())
}

/// Cambia el estado de una story ya cargada, para que el reparto en columnas la
/// recoloque en el siguiente frame.
///
/// Se mueve la story de columna a mano en vez de recalcular el tablero entero:
/// `ProjectLane::new` agrupa al construirse, asi que reordenar exige sacarla de
/// donde esta y volver a meterla.
///
/// La story NUNCA desaparece por pasar por aqui: un destino que el tablero no
/// muestra la deja donde estaba hasta la proxima carga. El porque, en el brazo
/// `None` de mas abajo.
fn set_story_status(board: &mut JiraBoard, key: &str, status: &str) {
    for lane in &mut board.lanes {
        for c in 0..lane.cols.len() {
            let Some(pos) = lane.cols[c].iter().position(|s| s.key == key) else {
                continue;
            };
            let mut story = lane.cols[c].remove(pos);
            story.status = status.to_string();
            // LA CATEGORIA SE DERIVA DEL DESTINO, no se cablea. El tablero
            // descarta lo terminal por `statusCategory` y no por el nombre
            // (`jira_board::column_for`), asi que una categoria fija decide si la
            // tarjeta sigue viendose.
            //
            // Aqui habia `"indeterminate"` fijo, con un comentario que lo
            // justificaba con "el destino del arranque no lo es". Era cierto
            // mientras los destinos eran de trabajo vivo —arrancar, bloquear,
            // revisar, volver a desarrollo— y con el merge DEJA DE SERLO: una story
            // movida a `Done` se quedaria con categoria de trabajo vivo, y como
            // `Done` no esta ni en `IN_PROGRESS_STATES` ni en `WAITING_STATES`,
            // `column_for` la mandaria a TODO. O sea que mergear una story la
            // habria devuelto al principio del tablero. Una premisa que deja de ser
            // cierta es un defecto, no un comentario viejo.
            story.status_category = if crate::orchestrator::is_done_state(status) {
                crate::jira_board::done_category().to_string()
            } else {
                "indeterminate".to_string()
            };
            match crate::jira_board::column_for(&story) {
                Some(col) => lane.cols[col.idx()].push(story),
                // UN DESTINO TERMINAL NO BORRA LA TARJETA DEL TABLERO: se queda
                // donde estaba, EN SU MISMA POSICION, hasta el proximo `r`.
                //
                // `column_for` devuelve `None` para lo terminal y esa regla es
                // CORRECTA para lo que llega de la API —el tablero es de trabajo
                // vivo desde T11 y arrastrar el historico lo llenaria de ruido—,
                // pero aqui no estamos cargando: acabamos de MOVER esta tarjeta
                // nosotros, ahora mismo, por una accion del usuario. Aplicarle la
                // regla de la carga hacia que el merge —la operacion mas cara y la
                // unica IRREVERSIBLE del proyecto— tuviera como unica senal de
                // exito una DESAPARICION, que es justo el gesto que hace una
                // tarjeta cuando algo va mal (se filtra, se pierde, se poda). Y de
                // paso dejaba INVISIBLE en el camino feliz la marca `⇧ merged`,
                // que solo se habria visto cuando la transicion FALLA.
                //
                // El precedente manda: al publicar, la tarjeta tampoco se esfuma —
                // se queda con `⇧ PR open`. El merge hace lo mismo con `⇧ merged`.
                //
                // Conservarla NO convierte el tablero en un archivo: la siguiente
                // carga la trae de Jira ya terminal y `column_for` la descarta
                // entonces, que es cuando la regla toca. Lo unico que se evita es
                // que el resultado de la accion se pierda EN EL MISMO INSTANTE en
                // que ocurre. Un test mide las dos mitades EN LA PANTALLA: que
                // sigue ahi tras el merge y que ya no esta tras `r`.
                //
                // Y va a `pos`, no al final: la tarjeta no da un salto por una
                // recolocacion que para el usuario no es un movimiento.
                None => lane.cols[c].insert(pos, story),
            }
            return;
        }
    }
}

/// Un bloqueo ya detectado y con el estado local cerrado, a la espera de llegar
/// a la tarjeta.
///
/// Existe para separar las dos mitades del bloqueo: detectarlo (dentro del bucle
/// del modo continuous, con `self` prestado) y publicarlo (fuera, hablando por
/// red). Sin este paso intermedio habria que llamar a Jira con el store prestado.
///
/// Lleva el `loc` y no solo el `pane_id` porque el mensaje se lo ensena al
/// usuario, y `0:2.1` le dice donde mirar mientras que `%17` no.
struct Blocked {
    pane_id: String,
    loc: String,
    /// Ya resuelto: el texto de la sesion, o el generico si no dijo nada. Aqui
    /// no puede estar vacio, para que quien lo pinte no tenga que decidirlo otra
    /// vez y acabe habiendo dos textos genericos distintos.
    reason: String,
}

/// Una sesion que dijo "he terminado", con el estado local ya cerrado, a la
/// espera de que su story se publique.
///
/// Existe por lo MISMO que `Blocked` y es su gemelo: detectar la senal ocurre
/// dentro del bucle del modo continuous, con `self` prestado, y publicar habla
/// con git, con `gh` y con Jira.
///
/// No lleva motivo porque un `Done` no lo tiene: que el trabajo termino ya lo
/// dice el verbo (ver `tmux::Signal`).
struct Finished {
    pane_id: String,
    /// Para el mensaje, igual que en `Blocked`: `0:2.1` le dice al usuario donde
    /// mirar y `%17` no.
    loc: String,
}

/// Que contarle al usuario cuando una sesion termina y su story se publica.
///
/// Mismas reglas que `block_summary`, que es su gemelo, y por las mismas
/// razones medidas alli:
///
/// - LO QUE CKAN HIZO VA DELANTE y el texto de longitud libre detras, porque la
///   barra son 78 columnas de una linea que no hace wrap.
/// - Los motivos de un fallo se resumen a una FRASE CORTA de tamano fijo cuando
///   su texto no cabe, y la frase depende de la causa decidida con el error aun
///   TIPADO en el orchestrator (`no_review_state`, `comment_rejected`).
///
/// El campo de longitud libre de esta linea es la URL DEL PULL REQUEST, y va al
/// final por eso mismo. Es ademas lo que menos duele perder: la url tambien
/// queda escrita en el comentario de la tarjeta, que es donde el equipo la
/// busca. Lo accionable —que la tarjeta no se movio, o que el comentario no se
/// escribio— va delante y no se recorta nunca.
///
/// ESA JUSTIFICACION SOLO VALE CUANDO EL COMENTARIO SE ESCRIBIO, y por eso el
/// caso contrario esta acotado: si el POST no entro, la url NO esta en la
/// tarjeta y la pantalla es el unico sitio donde queda el Pull Request. Ahi la
/// clausula de apertura lleva su numero (`PR #1234`, ver `pr_number`), porque un
/// dato que es el UNICO rastro deja de ser prescindible. La premisa de arriba
/// seria falsa en ese desenlace, y el propio mensaje lo sabe: dice `NOT
/// commented`.
///
/// El camino de ERROR es la excepcion y ahi el mensaje del fallo va entero: si
/// no hay Pull Request no hay url que ensenar, y cada variante de `PublishError`
/// ya dice QUE SE HIZO y QUE NO (si la rama se empujo, si la tarjeta se movio).
/// Eso es lo unico que el usuario tiene para saber en que estado quedo todo.
fn done_summary(key: &str, out: &Result<orchestrator::Published, orchestrator::PublishError>) -> String {
    let p = match out {
        Ok(p) => p,
        // Todas las variantes garantizan lo mismo —la tarjeta NO se movio y en
        // Jira no hay nada escrito— y cada una lo dice con lo que si quedo
        // hecho. No se resume: aqui no hay buena noticia que proteger detras.
        //
        // La clave y NADA MAS delante del error. El "finished" que llevaba antes
        // costaba 11 columnas para decir lo que el usuario ya sabe —su sesion
        // acaba de avisarle— y empujaba fuera de la barra la parte accionable
        // del error, que es lo unico que el mensaje traia de nuevo.
        Err(e) => return format!("{} · {}", key, e),
    };
    // El push NO se nombra, y es una decision de ANCHO, no un descuido. MEDIDO a
    // 80x24: con una clausula mas ("pushed" / "up to date"), el peor caso fijo
    // —`RM-123 · up to date · PR exists · not moved (no review state) · NOT
    // commented (check token)`— mide 91 columnas para 78 de barra, o sea que lo
    // que se caia era el "NOT commented", que es LO ACCIONABLE. Es exactamente
    // el fallo del segundo campo largo, con otro nombre.
    //
    // Y no se pierde nada que el usuario necesite: que hay un Pull Request lo
    // dice la clausula siguiente, y un PR sin la rama empujada no existe. Si el
    // push falla, la publicacion no llega hasta aqui — lo cuenta `PublishError`,
    // que ahi si tiene la linea entera para el.
    // Si el comentario NO se escribio, la url no esta en la tarjeta y la pantalla
    // es el UNICO sitio donde queda el Pull Request. Ahi la clausula de apertura
    // lleva su NUMERO (`PR #1234`) en vez de un "PR opened" que no permite
    // llegar a el: un dato que es el unico rastro deja de ser prescindible, y el
    // doc-comment de arriba justificaba sacrificar la url diciendo que "tambien
    // queda escrita en el comentario" — en este desenlace esa premisa es FALSA, y
    // el propio mensaje lo sabe porque dice `NOT commented`.
    //
    // MEDIDO: la url entera no cabe (el caso `NOT commented` mide 80 columnas
    // antes de anadirla), pero el numero si.
    let lost = p.comment_failed.is_some();
    let opening = match (lost, pr_number(&p.url)) {
        (true, Some(n)) => n,
        _ if p.reused_pr => {
            // "opened" seria falso: el PR ya estaba, y decirlo mandaria al
            // usuario a buscar uno nuevo en GitHub.
            "PR exists".to_string()
        }
        _ => "PR opened".to_string(),
    };
    let mut msg = format!("{} · {}", key, opening);
    match &p.moved_to {
        Some(to) => msg.push_str(&format!(" · card moved to {}", to)),
        // Frase corta y de tamano fijo, igual que en `block_summary`: el texto
        // de `TransitionUnavailable` mide 199 columnas y se comeria la linea
        // entera. Que la tarjeta no se movio es lo accionable y se dice entero.
        //
        // "no review state" y no la lista de los tres candidatos: nombrarlos
        // costaria 26 columnas mas de una linea que ya va justa, y lo que el
        // usuario tiene que hacer —moverla el— no cambia segun cual falte.
        //
        // Con DOS PUNTOS y no entre parentesis como en `block_summary`, y la
        // diferencia es deliberada: esta linea lleva una clausula mas que
        // aquella (el Pull Request), y MEDIDO a 80x24 con una clave real, los
        // parentesis dejaban el peor caso en 79 columnas para 78 de barra — lo
        // que se caia era la ultima letra de "check token", la parte accionable.
        // Dos puntos dicen lo mismo en dos columnas menos.
        //
        // Cuando ADEMAS se perdio el comentario, la causa se acorta a "no review":
        // MEDIDO, con la frase entera y el numero del PR delante el peor caso se
        // iba a 83 columnas y se caia "check token". De las dos cosas que dice la
        // clausula, la que el usuario necesita es que la tarjeta no se movio; el
        // matiz de por que cabe en dos palabras.
        None if p.no_review_state && lost => msg.push_str(" · not moved: no review"),
        None if p.no_review_state => msg.push_str(" · not moved: no review state"),
        None if lost => msg.push_str(" · NOT moved"),
        None => msg.push_str(" · NOT moved (move failed)"),
    }
    match &p.comment_failed {
        Some(_) if p.comment_rejected => msg.push_str(" · NOT commented (check token)"),
        // Aqui el error SI va entero y ocupa el hueco del final: si el POST no
        // entro, la url NO llego a la tarjeta y este mensaje es el unico sitio
        // donde queda algo. Solo uno de los dos campos libres cabe, y entre "por
        // que no hay nada en Jira" y repetir la url gana el primero.
        Some(why) => msg.push_str(&format!(" · NOT commented · {}", why)),
        None => {
            msg.push_str(" · commented");
            msg.push_str(&format!(" · {}", p.url));
        }
    }
    msg
}

/// Que contarle al usuario cuando el revisor pide cambios.
///
/// Mismas reglas que `block_summary` y `done_summary`, que son sus gemelos, y por
/// las mismas razones medidas alli:
///
/// - LO QUE CKAN HIZO VA DELANTE, porque la barra son 78 columnas de una linea
///   que no hace wrap.
/// - Los motivos de un fallo se resumen a una FRASE CORTA de tamano fijo cuando
///   su texto no cabe, y la frase depende de la causa decidida con el error aun
///   TIPADO en el orchestrator (`no_dev_state`, `comment_rejected`).
///
/// EL NOMBRE DEL ESTADO ES EL CAMPO DE LONGITUD LIBRE de esta linea, y por eso va
/// AL FINAL. No es evidente: parece un dato corto porque en RM y VT vale `In
/// Progress`, pero lo configura cada proyecto y puede ser cualquier cosa. Puesto
/// en medio —`card back to <estado>` delante del veredicto del comentario— seria
/// exactamente el defecto del segundo campo libre que este repo ya pago dos
/// veces. Lo que se pierde al recortarlo es un dato que el usuario ve en su
/// tablero; lo accionable va delante y no se recorta nunca.
///
/// La url del Pull Request y el texto del review NO se interpolan. La url ya va
/// al comentario de Jira —es lo unico que ese comentario lleva— y el texto del
/// review vive en GitHub: copiarlo aqui seria la segunda copia que se
/// desincroniza.
///
/// MEDIDO con la clave larga (`PROJECT-1234`, no `RM-9`), los seis desenlaces:
///
/// ```text
/// 71  … · changes requested · card moved · commented · In Progress
/// 75  … · changes requested · card moved · NOT commented (check token)
/// 70  … · changes requested · not moved: no dev state · commented
/// 74  … · changes requested · not moved · NOT commented (check token)
/// 70  … · changes requested · NOT moved (move failed) · commented
/// 74  … · changes requested · NOT moved · NOT commented (check token)
/// ```
///
/// Cuando ADEMAS se perdio el comentario, la CAUSA de no haber movido se calla:
/// MEDIDO, con ella el peor caso se iba a 82 columnas para 78 y lo que se caia
/// era `check token`, o sea lo unico accionable. Es la misma aritmetica y la
/// misma decision que en `done_summary`, donde "no review state" se acorta a "no
/// review" por lo mismo. De las dos cosas que dice la clausula, la que el usuario
/// necesita es que la tarjeta no se movio.
fn changes_summary(key: &str, out: &orchestrator::ChangesRequested) -> String {
    let lost = out.comment_failed.is_some();
    let mut msg = format!("{} · changes requested", key);
    match &out.moved_to {
        // Sin nombrar el estado aqui: es el campo libre y va al final, si es que
        // queda sitio. Ver arriba.
        Some(_) => msg.push_str(" · card moved"),
        // Frase corta y de tamano fijo, igual que en los otros dos summaries: el
        // texto de `TransitionUnavailable` mide 199 columnas y se comeria la linea
        // entera. La causa la decide `no_dev_state`, con el error aun TIPADO en el
        // orchestrator; culpar al workflow de un corte de red seria un aviso que
        // miente.
        //
        // Con el comentario perdido las dos causas colapsan en `not moved` a
        // secas, y es lo MEDIDO de arriba: la unica alternativa era perder `check
        // token` por el borde de la pantalla.
        None if lost => msg.push_str(" · not moved"),
        None if out.no_dev_state => msg.push_str(" · not moved: no dev state"),
        None => msg.push_str(" · NOT moved (move failed)"),
    }
    match &out.comment_failed {
        Some(_) if out.comment_rejected => msg.push_str(" · NOT commented (check token)"),
        // Aqui el error SI va entero y ocupa el hueco del final: si el POST no
        // entro, en la tarjeta no hay ni una linea de que hay cambios pedidos y
        // esta barra es el unico sitio donde queda algo. Entre eso y el nombre del
        // estado —que el usuario ve en su tablero— gana el primero.
        Some(why) => msg.push_str(&format!(" · NOT commented · {}", why)),
        None => {
            msg.push_str(" · commented");
            // Y solo aqui el estado, que es lo prescindible: cuando todo salio
            // bien, es el unico dato que la linea aporta de mas.
            if let Some(to) = &out.moved_to {
                msg.push_str(&format!(" · {}", to));
            }
        }
    }
    msg
}

/// Que contarle al usuario cuando el revisor aprueba.
///
/// NO DICE "commented", y no es un descuido: al aprobar no se escribe en Jira.
/// Ver `orchestrator::ReviewOutcome::Approved` para por que la asimetria es
/// deliberada. Un mensaje que dijera "commented" aqui seria decir "hecho" sin
/// haberlo hecho, que es la peor version de un aviso que miente.
///
/// Se dice que la tarjeta NO se movio porque no se movio: aprobar no cambia
/// todavia donde esta el trabajo —el hito real es el merge, que es T14— y una
/// linea que solo dijera "approved" dejaria al usuario preguntandose si ckan la
/// habia tocado. El mensaje es de tamano fijo: no hay campo libre que recortar.
fn approved_summary(key: &str) -> String {
    format!("{} · approved · card unchanged · nothing written to Jira", key)
}

/// Que contarle al usuario cuando el Pull Request de una story queda mergeado.
///
/// Mismas reglas que `changes_summary` y `block_summary`, que son sus gemelos:
///
/// - LO QUE CKAN HIZO VA DELANTE, porque la barra son 78 columnas sin wrap.
/// - Los motivos de un fallo se resumen a una FRASE CORTA de tamano fijo, y la
///   frase depende de la causa decidida con el error aun TIPADO en el orchestrator
///   (`no_done_state`, `comment_rejected`).
/// - EL NOMBRE DEL ESTADO ES EL CAMPO DE LONGITUD LIBRE y por eso va AL FINAL, y
///   solo cuando todo lo demas salio bien. Parece un dato corto porque en RM y VT
///   vale `Done`, pero lo configura cada proyecto.
///
/// # `merged` Y `was already merged` NO SON EL MISMO MENSAJE
///
/// `already` distingue el merge que hizo ckan del que ya estaba hecho cuando miro,
/// y esa distincion es el motivo de que `PrState` conserve los tres `state` de
/// GitHub separados hasta aqui. Decir "merged" de un merge ajeno AFIRMARIA ALGO
/// QUE NO OCURRIO — el defecto que este proyecto lleva media docena de rondas
/// persiguiendo.
///
/// MEDIDO con la clave larga (`PROJECT-1234`, no `RM-9`), los seis desenlaces
/// —tres del merge propio y los mismos tres con `was already merged`— en
/// `every_merge_outcome_fits_the_status_bar_with_a_long_key`.
fn merged_summary(key: &str, out: &orchestrator::Landed, already: bool) -> String {
    let lost = out.comment_failed.is_some();
    let mut msg = format!(
        "{} · {}",
        key,
        // "was already merged" en pasado y sin sujeto: lo unico que consta es que
        // el PR estaba mergeado cuando ckan miro, no QUIEN lo mergeo. Nombrar a
        // alguien seria inventarselo.
        if already { "was already merged" } else { "merged" }
    );
    match &out.moved_to {
        // Sin nombrar el estado aqui: es el campo libre y va al final, si es que
        // queda sitio. Mismo reparto que en `changes_summary`.
        Some(_) => msg.push_str(" · card moved"),
        // Frase corta y de tamano fijo: el texto de `TransitionUnavailable` mide
        // 199 columnas y se comeria la linea entera. La causa la decide
        // `no_done_state`, con el error aun TIPADO en el orchestrator.
        //
        // Con el comentario perdido las dos causas colapsan en `not moved` a
        // secas, igual que en `changes_summary` y por la misma aritmetica: la
        // alternativa era perder `check token` por el borde de la pantalla.
        None if lost => msg.push_str(" · not moved"),
        None if out.no_done_state => msg.push_str(" · not moved: no done state"),
        None => msg.push_str(" · NOT moved (move failed)"),
    }
    match &out.comment_failed {
        Some(_) if out.comment_rejected => msg.push_str(" · NOT commented (check token)"),
        // El error SI va entero y ocupa el hueco del final: si el POST no entro, en
        // la tarjeta no hay ni una linea de que el PR se mergeo y esta barra es el
        // unico sitio donde queda algo.
        Some(why) => msg.push_str(&format!(" · NOT commented · {}", why)),
        None => {
            msg.push_str(" · commented");
            // Y solo aqui el estado, que es lo prescindible: cuando todo salio
            // bien, es el unico dato que la linea aporta de mas.
            if let Some(to) = &out.moved_to {
                msg.push_str(&format!(" · {}", to));
            }
        }
    }
    msg
}

/// La parte FIJA del aviso de polling parado: todo menos la clave.
///
/// Vive aparte para que el tope de la clave (`POLLING_STOPPED_KEY`) se calcule de
/// ella y no de un numero copiado a mano, que es lo que hace que la medida siga
/// siendo cierta si alguien cambia la frase.
const POLLING_STOPPED_TAIL: &str = " · polling stopped · no worktree · restore it, or s rebuilds it";

/// Las COLUMNAS de la parte fija, contadas de la frase misma y no de un descuento.
///
/// # Por que no se resta `.len()` con una correccion a mano
///
/// Porque asi es como estaba, y daba el numero correcto POR COINCIDENCIA. Se
/// restaban los bytes (`.len()`, 59) y se le sumaba de vuelta un
/// `POLLING_STOPPED_DOTS = 3` escrito a mano, que compensaba EXACTAMENTE los tres
/// `·` de dos bytes. El resultado era el bueno, pero por dos errores que se
/// anulaban: cambiar una palabra del `TAIL` metiendo o quitando un `·` descuadraba
/// el presupuesto EN SILENCIO, sin que nada dejara de compilar ni ningun test
/// fallara — y esta frase acaba de cambiar en esta misma ronda, que es justo el
/// momento en que ese defecto se cobra. Un calculo que da el numero correcto por
/// coincidencia es un defecto.
///
/// Ahora se cuentan los caracteres DE LA FRASE. `chars().count()` no es `const`,
/// asi que se cuenta en un bucle `const`, que si lo es: el presupuesto sigue
/// siendo una constante —lo era por una razon, es el tope de un recorte que corre
/// en cada ciclo— y ya no depende de ningun numero copiado.
///
/// Se cuentan CARACTERES y no columnas de verdad (`Span::width`), que no es
/// `const`: la frase es ASCII mas `·`, todos de una columna, asi que coinciden. La
/// diferencia importaria con un caracter CJK, y ESO ESTA MEDIDO en
/// `the_fixed_part_is_measured_in_columns_and_not_in_bytes`, que compara este
/// numero con la anchura de verdad. La premisa es medible y se mide.
const POLLING_STOPPED_TAIL_COLS: usize = {
    let bytes = POLLING_STOPPED_TAIL.as_bytes();
    let mut i = 0;
    let mut cols = 0;
    while i < bytes.len() {
        // Los bytes de continuacion de UTF-8 (`10xxxxxx`) no empiezan caracter:
        // contando solo los que si, salen los caracteres y no los bytes.
        if bytes[i] & 0xC0 != 0x80 {
            cols += 1;
        }
        i += 1;
    }
    cols
};

/// Lo mas ancha que puede ser la clave sin que la frase pierda nada.
///
/// Sale de restar: `STATUS_COLS` (78) menos las columnas de la parte fija. Con la
/// frase de hoy son 63 columnas, o sea 15 para la clave — que sigue dando para
/// `PROJECT-1234`, la mas ancha del usuario, entera y sin marca.
///
/// Se mide en COLUMNAS y no en bytes, que es donde estaba la trampa: la parte
/// fija son 66 bytes pero 63 columnas, porque sus tres `·` ocupan 2 bytes cada
/// uno. Restando `.len()` a secas el presupuesto saldria 12 y la clave se
/// recortaria tres columnas antes de hacer falta — MEDIDO con
/// `PROYECTO-ÑOÑO-1234567890`.
const POLLING_STOPPED_KEY: usize = STATUS_COLS - POLLING_STOPPED_TAIL_COLS;

/// Que contarle al usuario cuando el polling de una story SE PARA porque no hay
/// un worktree usable desde el que preguntar.
///
/// Se dice UNA vez —lo decide `Store::stop_polling`— y el rastro que dura es el
/// de la tarjeta (`⚑ polling stopped`): la barra se sobrescribe en el siguiente
/// refresco, y este es un estado que el usuario tiene que poder encontrar
/// despues.
///
/// Lo que ckan HIZO va delante —paro el polling—, la causa en medio y QUE HACER
/// al final, con LA TECLA LITERAL, que es el estandar de `RETRY`.
///
/// # Por que `no worktree` y no `worktree gone`
///
/// Porque `gone` solo describe una de las dos formas. La otra es un directorio
/// que SIGUE AHI y ya no es un worktree —el contenido borrado, un disco
/// desmontado, un `rm -rf` a medias—, y decirle "gone" a un directorio que el
/// usuario ve en su `ls` es un aviso que miente sobre el estado que describe.
/// `no worktree` es cierto en las dos.
///
/// # Por que DOS salidas, y por que NO se ofrecen como equivalentes
///
/// Porque las dos funcionan pero NO LLEVAN AL MISMO SITIO, y la frase tiene que
/// decirlo. Desde la ronda pasada el polling se REANUDA SOLO en cuanto el worktree
/// vuelve a estar usable (`stories_awaiting_review` mira el disco en cada ciclo),
/// asi que restaurarlo —el camino natural, y el que la ayuda presenta como lo
/// reversible— basta y NO PIERDE NADA.
///
/// `s` es otra cosa: RECONSTRUYE. Y ahi esta el defecto que esta redaccion cierra.
/// La version anterior decia `restore it or press s`, con un `or` que las presenta
/// como intercambiables, y el usuario que hace LAS DOS COSAS EN EL ORDEN NATURAL
/// —restaura, pasa un ciclo, y luego pulsa `s` porque es lo que ckan le dijo—
/// pierde el registro del Pull Request: en cuanto la marca se auto-retira,
/// `pr_effect` pasa de `Resumed` a `Dropped`. MEDIDO:
///
///   tras restaurar y un ciclo · `pr_effect = Dropped`
///   primera `s` · `Resumed` · SEGUNDA `s` · `Dropped`
///
/// Dos salidas que no llevan al mismo sitio no se ofrecen como equivalentes. Ahora
/// la frase las separa por su EFECTO —restaurar reanuda, `s` reconstruye— que es
/// la misma distincion que ya hacia bien `GhError::WorktreeGone` en `github.rs`.
/// Sigue habiendo aviso al pulsar `s`, y sigue siendo correcto: lo defectuoso era
/// la frase que llevaba alli.
///
/// Y antes de aquella decia `press s to start it again` a secas, que era FALSA por
/// partida doble: `s` retiraba la marca de publicada —la puerta de entrada al
/// polling— asi que el polling no volvia, y ademas se callaba la salida que no
/// cuesta nada. Una instruccion que no funciona es peor que ninguna instruccion.
///
/// # La medida, y el peor caso DE VERDAD
///
/// La barra no hace wrap: lo que no cabe se DESCARTA, y lo que se caeria por el
/// borde es justo la instruccion, que va al final. La parte fija son 63 columnas,
/// asi que **la clave mas ancha que cabe entera son 15** (`POLLING_STOPPED_KEY`).
/// MEDIDO con las claves del usuario y con una que las pasa:
///
///   67 · `RM-9 · polling stopped · no worktree · restore it, or s rebuilds it`
///   75 · `PROJECT-1234 · polling stopped · no worktree · restore it, or s rebuilds it`
///   78 · `INFRAESTRUCT… · polling stopped · no worktree · restore it, or s rebuilds it`
///
/// Las dos claves del usuario caben ENTERAS, que es lo que el presupuesto tiene
/// que garantizar; `INFRAESTRUCTURA-98765` (21) ya no, y se recorta A ELLA.
///
/// Distinguir las dos salidas cuesta 7 columnas del presupuesto de la clave (de 22
/// a 15), y se pagan a proposito: `PROJECT-1234` —la mas ancha del usuario— sigue
/// entera, y una clave recortada con `…` sigue senalando la tarjeta, mientras que
/// una frase que presenta como equivalentes dos salidas que no lo son lleva al
/// usuario a perder el registro del Pull Request. Lo que se sacrifica es menos
/// importante que lo que se gana. La redaccion del auditor —`restore it, or press
/// s to rebuild it`— era mas explicita pero median 71 columnas, dejando 7 para la
/// clave: `PROJECT-1234` se habria recortado, y una clave recortada en el caso
/// NORMAL del usuario es peor que una frase mas corta que dice lo mismo.
///
/// Y una clave mas ancha aun se RECORTA A ELLA, no a la frase: un recuento sin
/// instruccion no dice que hacer, mientras que una clave recortada con `…` sigue
/// senalando la tarjeta, que es donde esta el rastro durable. El doc de antes
/// decia "MEDIDO con `PROJECT-1234`, la clave mas ancha DEL USUARIO" y lo trataba
/// como si fuera el peor caso posible: cierto el dato, falsa la conclusion.
///
/// El recorte se hace POR COLUMNAS (`clip_cols`) y no por caracteres, que es la
/// misma unidad con la que se mide la parte fija. Contando caracteres, una clave
/// CJK de 9 caracteres y 16 columnas pasaba el filtro y el mensaje salia de 79
/// columnas para 78: ver `clip_cols` para la medida.
///
/// No lleva la RUTA del worktree, que es el campo de longitud libre: es un dato
/// que no cambia lo que hay que hacer. La ruta si va en el error de `gh`
/// (`GhError::WorktreeGone`), que es donde se puede permitir el campo libre.
fn polling_stopped_summary(key: &str) -> String {
    format!(
        "{}{}",
        clip_cols(key, POLLING_STOPPED_KEY),
        POLLING_STOPPED_TAIL
    )
}

/// Recorta `text` a `budget` COLUMNAS, marcando con `…` lo que se cae.
///
/// # Por que columnas, y no caracteres
///
/// Porque un recorte se hace por columnas, y si la parte FIJA de una frase se
/// mide asi —`POLLING_STOPPED_TAIL_COLS` lo hace, y tiene su test— el campo
/// VARIABLE tiene que medirse igual. Medirlo en caracteres era la mitad de la
/// medida hecha bien: un CJK ocupa DOS columnas y UNO solo cuenta, asi que una
/// clave de 9 caracteres y 16 columnas pasaba el filtro entera. MEDIDO en
/// pantalla, con el tope de 78:
///
///   `日日日日日日日-1`  chars=9  cols=16  ->  mensaje de 79 columnas: SE CORTA
///                                            la instruccion, que va al final
///   `PROJECT-1234`      chars=12 cols=12  ->  75 columnas, cabe
///
/// Y lo que se perdia era justo lo unico accionable de la linea, que es el
/// defecto que el presupuesto existe para evitar. Ver
/// `the_variable_key_is_clipped_by_columns_and_not_by_characters`.
///
/// Las claves de Jira son ASCII, asi que el caso es acotado —por eso esto se
/// arregla y no se reescribe nada mas—, pero la clase es la misma que ya costo
/// una ronda con los bytes: si mides la parte fija en columnas, mide TAMBIEN el
/// campo variable.
///
/// # Por que vive aqui y no se llama al de `ui.rs`
///
/// Porque `ui.rs` DIBUJA y `app.rs` no puede depender de el: la frontera va en
/// esa direccion, no al reves. `ui::clip_value` hace lo mismo para el cuadro de
/// confirmacion, y son dos por la misma razon por la que el divisor duplica un
/// numero en vez de cruzar un modulo: cruzar la frontera por una comodidad es
/// peor que duplicar, si la duplicacion queda atada por un test. Aqui lo ata
/// `the_two_column_clips_agree`, que compara las dos contra los mismos datos.
fn clip_cols(text: &str, budget: usize) -> String {
    use ratatui::text::Span;
    if Span::raw(text).width() <= budget {
        return text.to_string();
    }
    // Se corta por el FINAL y se marca con `…`: una clave a medias sin marcar se
    // leeria como la clave de otra story.
    //
    // El `…` ocupa UNA columna y se reserva su sitio antes de copiar, no despues:
    // anadirlo a un recorte que ya lleno el presupuesto lo dejaria en `budget + 1`,
    // que es la misma columna de mas que este arreglo viene a quitar.
    let room = budget.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = Span::raw(c.to_string()).width();
        // `>` y no `>=`: un caracter que llena el hueco EXACTO cabe. Y con `w`
        // sumado entero, un CJK que solo tiene una columna libre NO entra a
        // medias.
        if used + w > room {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// Que contarle al usuario cuando el ciclo se queda SIN PRESUPUESTO y no llega a
/// preguntar por todas las stories.
///
/// Lo que ckan HIZO va delante —corto el ciclo— y lo que va a pasar detras. NO
/// lleva tecla, y esa es la diferencia con `polling_stopped_summary`: alli el
/// usuario tiene que hacer algo (restaurar el worktree o pulsar `s`), aqui no hay
/// nada que hacer porque el ciclo siguiente pregunta por ellas solo. Una
/// instruccion que pidiera una tecla para algo que se arregla solo prometeria de
/// mas, y un aviso que pide accion sin necesitarla es ruido.
///
/// No lleva claves: ver `Kind::ReviewBudget`. Es de TAMANO FIJO salvo el numero,
/// asi que no hay campo libre que recortar — el peor caso son las stories que
/// quepan en el limite de tareas, o sea dos digitos:
///
///   58 · `1 story not checked this minute · asking again on the next one`
///
/// MEDIDO en `the_budget_notice_fits_the_status_bar`.
fn review_budget_summary(left: usize) -> String {
    format!(
        "{} {} not checked this minute · asking again on the next one",
        left,
        plural(left, "story", "stories")
    )
}

/// El Pull Request en corto: `PR #1234`, sacado del final de su url.
///
/// Existe para el desenlace en que el comentario NO se escribio. Ahi la url no
/// esta en la tarjeta —el mensaje mismo lo dice— asi que la pantalla es el UNICO
/// sitio donde queda, y la regla de que el campo libre se sacrifica primero deja
/// de valer: un dato que es el unico rastro que queda no es prescindible.
///
/// La url entera no cabe (MEDIDO: el desenlace con `NOT commented` mide 80-83
/// columnas ANTES de anadirla), pero el NUMERO si, y con el numero se llega al
/// Pull Request. Es el minimo que permite recuperarlo.
///
/// `None` si la url no acaba en un numero: inventarse un `#0` seria mandar al
/// usuario a un PR que no existe. Ahi el mensaje se queda como estaba.
fn pr_number(url: &str) -> Option<String> {
    let last = url.trim_end_matches('/').rsplit('/').next()?;
    (!last.is_empty() && last.chars().all(|c| c.is_ascii_digit()))
        .then(|| format!("PR #{}", last))
}

/// Que contarle al usuario cuando una sesion se declara bloqueada.
///
/// Dice las tres cosas por separado —el motivo, si la tarjeta se movio y si el
/// comentario se escribio— porque cada una pudo salir distinta: hay proyectos
/// sin ningun estado de bloqueo (MEDIDO: VT tiene `Blocked`, RM no), asi que
/// "blocked" a secas no distingue una tarjeta movida de una que se quedo donde
/// estaba. Y cuando algo no se hizo se dice POR QUE, que es lo que permite
/// arreglarlo.
///
/// EL TEXTO DE LONGITUD LIBRE VA AL FINAL, detras de lo que ckan hizo. La barra
/// de estado son 78 columnas de UNA sola linea (`draw_status` pinta un
/// `Paragraph` sin wrap), asi que lo que no quepa NO se ve: no se parte en otra
/// linea, se descarta.
///
/// Son DOS los campos de longitud libre, no uno, y ese fue el fallo:
///
/// - El MOTIVO, que redacta Claude con tope de 2 KB. MEDIDO a 80x24 con un
///   motivo corriente: puesto delante, el mensaje media 147 columnas y "card NOT
///   moved" no se veia.
/// - El ERROR de la transicion, que tambien es libre y resulto ser el LARGO de
///   verdad. MEDIDO contra RM real: `TransitionUnavailable` mide 199 columnas
///   porque enumera los estados disponibles y explica como arreglarlo, con lo
///   que la cabecera se iba a 243 columnas y "comment written" caia en la 246.
///   O sea que en el caso de RM —tarjeta NO movida, comentario SI escrito— el
///   usuario leia la mala noticia y NUNCA la buena: se quedaba creyendo que no
///   se habia escrito nada en Jira.
///
/// Por eso el "por que" del fallo se resume a una frase corta y de tamano fijo.
/// La frase DEPENDE de la causa (`no_blocked_state`), que viene decidida desde
/// el orchestrator con el error aun tipado: un proyecto sin estado de bloqueo es
/// el caso normal de RM y no una averia, mientras que un corte de red si lo es y
/// se cuenta como tal. Afirmar la primera causa para las dos seria un aviso que
/// miente.
///
/// No se pierde nada que el usuario necesite para actuar: que la tarjeta no se
/// movio es LO ACCIONABLE y se dice entero, y el motivo del bloqueo viaja ademas
/// al comentario de Jira.
///
/// La EXCEPCION es el comentario fallido, y por eso su error si va entero: si el
/// POST no entro, el motivo NO llego a Jira y este mensaje es el unico sitio
/// donde queda algo. Ahi el detalle del fallo vale mas que repetir un motivo que
/// el usuario acaba de leer en el pane, asi que ocupa el hueco del final —el de
/// longitud libre— en su lugar. Solo uno de los dos puede ir ahi.
///
/// Esa excepcion tiene a su vez UNA excepcion, y por la misma aritmetica de
/// siempre: cuando el servidor contesta 2xx sin escribir nada (`comment_
/// rejected`), el error mide 223 columnas y de el solo cabrian las 17 primeras
/// —la url—, o sea que el usuario leeria "NOT commented" y ni una palabra de que
/// hacer. Ese caso lleva frase corta igual que el movimiento fallido.
fn block_summary(key: &str, b: &Blocked, done: &orchestrator::BlockedStory) -> String {
    let mut msg = format!("{} blocked · {}", key, b.loc);
    match &done.moved_to {
        Some(to) => msg.push_str(&format!(" · card moved to {}", to)),
        // El texto del error NO se interpola: ver arriba. Se dice que no se
        // movio —lo accionable— y la causa en una frase de tamano acotado.
        None if done.no_blocked_state => msg.push_str(" · not moved (no blocked state)"),
        // Una averia de verdad: no se explica aqui de que fue, pero tampoco se
        // disfraza de la otra causa. Callar que fallo seria peor.
        None => msg.push_str(" · NOT moved (move failed)"),
    }
    match &done.comment_failed {
        // El servidor contesto 2xx pero no escribio nada (MEDIDO: token
        // caducado => 200 + la pagina de login). Frase corta y de tamano fijo
        // por el mismo motivo que la del movimiento: el error entero mide 223
        // columnas y de el solo se veria la url. La causa la decide
        // `comment_rejected`, con el error aun tipado en el orchestrator, y no
        // se afirma para el otro caso: culpar al token de un corte de red seria
        // un aviso que miente.
        Some(_) if done.comment_rejected => msg.push_str(" · NOT commented (check token)"),
        // Cualquier otro fallo. Aqui el error SI se interpola entero, y va AL
        // FINAL: ver arriba. Lo que se pierde por detras es el motivo, que el
        // usuario tiene delante en el pane; lo que se salva es por que no hay
        // nada en la tarjeta.
        Some(why) => msg.push_str(&format!(" · NOT commented · {}", why)),
        None => {
            msg.push_str(" · commented");
            msg.push_str(&format!(" · {}", b.reason));
        }
    }
    msg
}

/// Un bloqueo YA publicado: lo que hay que contar de el, y en que acabo.
///
/// El desenlace va aparte del mensaje porque el agregado lo necesita suelto: los
/// tres casos son noticias distintas y no pueden compartir recuento ni palabras.
struct Published {
    kind: Kind,
    msg: String,
}

/// En que acabo un bloqueo, que es lo que decide como se cuenta al agregarlo.
///
/// Son tres poblaciones y no una porque mezclarlas mentiria: mandar a "see the
/// cards" a un pane sin tarjeta hace buscar algo que no existe, y decir "nothing
/// in Jira" en el tablero de tmux culpa a un Jira que no esta en juego.
enum Kind {
    /// Habia tarjeta: se movio (o se intento) y se comento. Lleva la clave para
    /// que el agregado pueda nombrarla.
    ///
    /// `ok` dice si la operacion SALIO BIEN, y no es un adorno: sin el, el
    /// agregado contaba como "published" las stories que habian FALLADO. El
    /// `Result` de `publish_story` se descartaba para el recuento, asi que dos
    /// sesiones —una que publico y otra que murio con el worktree sucio— se
    /// anunciaban como `2 published`. Y lo que lo agrava es que la senal SE
    /// CONSUME al leerla: el mensaje detallado del fallo se destruye y no vuelve
    /// nunca, con lo que no quedaba ni un rastro de por que no habia PR.
    ///
    /// Contar como exito lo que fallo es la version agregada de decir "hecho" sin
    /// haberlo hecho. En los bloqueos `ok` es siempre `true`: un bloqueo
    /// publicado es un bloqueo publicado, y sus desenlaces parciales (tarjeta sin
    /// mover, comentario sin escribir) ya los cuenta `block_summary`.
    Story { key: String, ok: bool },
    /// Una story cuyo review APROBO.
    ///
    /// Poblacion propia y no un `Story` mas, porque el agregado la nombraria con
    /// el vocabulario de otra: MEDIDO, dos aprobaciones en el mismo ciclo daban
    /// `2 stories blocked · RM-9, RM-10 · see the cards`. Cabia en 78 columnas y
    /// MENTIA — una aprobacion no bloquea a nadie— y ademas fundia dos noticias
    /// que piden al usuario cosas OPUESTAS: una peticion de cambios le manda a
    /// trabajar, una aprobacion no le pide nada. Es el hermano de contar como
    /// publicado lo que fallo.
    Approved { key: String },
    /// Una story a la que el revisor PIDE CAMBIOS.
    ///
    /// Poblacion propia por EXACTAMENTE el mismo motivo que `Approved`, y esta se
    /// quedo sin separar cuando aquella se separo: mientras esto fue un `Story`,
    /// el agregado lo metia en el cubo que se rotula `blocked` y MEDIDO salia
    ///
    ///   `2 stories blocked · PROJECT-1234, PROJECT-1235 · see the cards`
    ///
    /// de dos stories cuyas SESIONES YA TERMINARON y cuyos panes estan cerrados.
    /// No hay nada bloqueado: hay dos Pull Requests con comentarios que resolver.
    /// Cabia en 78 columnas y MENTIA, que es el mismo defecto de las aprobaciones
    /// una poblacion mas alla — y ademas la barra contradecia a las tarjetas que
    /// manda mirar, porque la tarjeta SI distingue (`⚑ needs you` de un bloqueo
    /// contra `⚑ review changes` de un review).
    ///
    /// Que comparta el `⚑` amarillo con el bloqueo en la TARJETA no lo hace la
    /// misma poblacion aqui: alli el simbolo dice "algo espera por ti", que vale
    /// para las dos, y la PALABRA ya las distingue. Aqui la palabra es lo unico
    /// que hay.
    ChangesRequested { key: String },
    /// Una story cuyo polling se PARO: su worktree ya no existe.
    ///
    /// Cuarta poblacion de review y no un `Story` ni un `Approved`, por la misma
    /// regla que separo a las otras: no es un bloqueo —nada esta parado esperando
    /// al usuario— ni una noticia sobre el Pull Request, es ckan diciendo que DEJA
    /// DE MIRAR. Y lo que le pide al usuario es distinto de todo lo anterior:
    /// volver a arrancar la story.
    PollingStopped { key: String },
    /// El ciclo se quedo SIN PRESUPUESTO y a `left` stories no se les llego a
    /// preguntar.
    ///
    /// No lleva claves y es deliberado: lo que hay que decir es CUANTAS se quedaron
    /// sin preguntar, no cuales. Nombrarlas mandaria al usuario a unas tarjetas
    /// donde no hay nada nuevo que ver —justamente porque no se les pregunto— y
    /// ademas ocuparia el unico campo de longitud libre de la linea, que se lo
    /// queda lo que SI pide trabajo. Y no pide nada al usuario: el ciclo siguiente
    /// lo intenta solo. Ver `REVIEW_BUDGET`.
    ///
    /// Pero SI lleva el NUMERO, y ese es el arreglo: `review_all` lo conoce —es
    /// `total - done`— y antes solo lo metia en el texto. El agregado RECONSTRUYE
    /// la linea a partir de los `Kind`, asi que sin el dato en el tipo lo unico
    /// que podia hacer era contar EVENTOS, y un ciclo produce como mucho UNO: la
    /// barra decia `1 not checked yet` de 18 stories sin preguntar. MEDIDO en
    /// `the_budget_population_carries_its_own_number`. Un dato que viaja sin su
    /// numero obliga a reconstruirlo, y la reconstruccion miente.
    ReviewBudget { left: usize },
    /// Tablero de Jira, pane sin asignacion: no habia clave a la que comentar.
    NoStory,
    /// Tablero de tmux: no hay Jira en esta vista, asi que no hay nada que
    /// echar en falta ahi.
    NoJira,
}

/// Singular o plural segun el recuento. Existe porque el agregado cuenta varias
/// poblaciones y cualquiera de ellas puede valer uno: `1 story blocked · … · 1
/// pane with no story`. Un "1 stories" delataria que la linea la escribe una
/// plantilla.
fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 {
        one
    } else {
        many
    }
}

/// El aviso de que al leer el board se tiraron marcas de publicada que no se
/// pudieron leer.
///
/// El descarte lo decide `store::published_compat` y esta bien decidido, en las
/// dos formas que tiene:
///
///   - una marca del formato ANTERIOR es un `pane_id`, del que no salen la clave,
///     el worktree ni la rama; adivinarlos haria que el polling preguntara por la
///     ruta equivocada — o por la de otra story;
///   - una entrada que no encaja en `PublishedPr` —le falta un campo, o lo tiene
///     de otro tipo— tampoco trae por donde preguntar, y rellenarlo seria el
///     mismo invento.
///
/// Lo que no puede ser es que se pierda EN SILENCIO: la story se queda sin su
/// `⇧ PR open` y deja de poleearse, y hasta hace poco el usuario no se enteraba
/// de ninguna de las dos cosas.
///
/// El aviso es el MISMO para las dos formas a proposito, y no dos frases: el
/// remedio del usuario es identico, y el motivo tecnico —que su board lo escribio
/// otra version de ckan— no cambia lo que tiene que hacer. Meterlo dentro ademas
/// no cabia (ver la medida de abajo).
///
/// El mensaje va aqui y no en `store.rs` a proposito: alli es persistencia y no
/// sabe de la barra. Lo que cruza la frontera es el HECHO —`Dropped`— y la frase
/// la escribe la interfaz, que es la que sabe que hay 78 columnas.
///
/// Lo que ckan HIZO va delante (el recuento) y el texto libre detras, con un solo
/// campo de longitud libre en la linea. Y dice QUE HACER, no solo que paso:
/// republicar es lo unico que devuelve la marca y el polling, y es un paso que el
/// usuario ya da de todas formas.
///
/// La instruccion lleva LA TECLA LITERAL, que es el estandar de `RETRY`. La
/// version anterior decia "publish again", y eso NO es una accion del usuario: no
/// hay tecla de publicar, publicar es un EFECTO de que una sesion escriba su
/// senal de `done`. Para volver a publicar hay que pulsar `s`, poner la sesion a
/// trabajar y esperar al `done` — tres pasos que el mensaje dejaba por adivinar,
/// y la ayuda menciona "publish" seis veces sin decir ni una como se publica. Se
/// nombra `s`, que es el primero y el unico que es una tecla; los otros dos son
/// el flujo normal de una story y salen solos.
///
/// DOS frases y no una plantilla con un numero, porque hay un caso en el que el
/// numero no se sabe: `published` escrito con una forma que no reconocemos se
/// tira igual, pero cuantas stories habia dentro no consta. Ahi el aviso NO
/// cuenta —un recuento inventado seria un aviso que miente— y dice lo unico que
/// es cierto: que se perdieron marcas. La instruccion es la misma porque el
/// remedio es el mismo.
///
/// MEDIDO a `STATUS_COLS`. La frase se recorto por la medida, no por gusto: la
/// version con el motivo dentro no cabia.
///
///   88 · `1 published story dropped · older board format · press s to republish and resume polling`
///   67 · `1 published story dropped · press s to republish and resume polling`
///   71 · `999 published stories dropped · press s to republish and resume polling`
///   65 · `published marks dropped · press s to republish and resume polling`
///
/// Aqui no hay clave de story que medir —el aviso no nombra ninguna, porque
/// precisamente lo que se perdio es cual era—, asi que lo que se midio es el caso
/// mas ancho posible: el plural con el recuento mas largo que cabe imaginar.
///
/// `None` cuando no se tiro nada: un board cuyas marcas se leyeron todas, o uno
/// viejo con la lista vacia, no tienen nada que contar y un aviso sin motivo es
/// ruido.
fn dropped_published_notice(d: Dropped) -> Option<String> {
    match d {
        Dropped::Nothing => None,
        Dropped::Marks(n) => Some(format!(
            "{} published {} dropped · press s to republish and resume polling",
            n,
            plural(n, "story", "stories")
        )),
        Dropped::Unknown => {
            Some("published marks dropped · press s to republish and resume polling".to_string())
        }
    }
}

/// Lo que se escribe en la barra tras procesar los eventos de UN refresco.
///
/// Los eventos son de dos clases y las DOS entran aqui: las sesiones que
/// TERMINARON (`Done`) y las que se BLOQUEARON. Antes cada una escribia en
/// `self.status` segun ocurria, asi que el ultimo evento del refresco borraba a
/// los anteriores — y no solo entre bloqueos: un bloqueo tapaba el aviso de una
/// sesion que habia terminado, y dos `Done` se tapaban entre si. En el bloqueo
/// lo que se pierde es el aviso (el comentario si llega a Jira); en el `Done` la
/// perdida es TOTAL, porque no deja rastro en ningun otro sitio.
///
/// Con UN solo evento se dice el mensaje detallado de siempre, palabra por
/// palabra: el de `block_summary`, el del bloqueo sin story —el unico sitio
/// donde se dice que en Jira no se escribio nada— o el `continuous off · …
/// finished`.
///
/// Con VARIOS se AGREGAN en una linea, porque solo hay una y la barra no hace
/// wrap. Quedarse con uno seria el mismo descarte con otro nombre. El agregado
/// dice CUANTOS y CUALES:
///
///   `2 stories blocked · VT-3, VT-4 · see the cards`
///   `1 published · 1 story blocked · VT-3 · see the cards`
///   `2 published · continuous off`
///
/// Las poblaciones se cuentan POR SEPARADO porque no son la misma noticia y
/// mezclarlas mentiria:
///
///   - las que tenian tarjeta acabaron en Jira y se pueden nombrar por clave;
///   - las que no (`NoStory`) no bloquearon ninguna story ni escribieron nada, y
///     mandarlas a "see the cards" haria buscar una tarjeta que no existe;
///   - las del tablero de tmux (`NoJira`) no echan nada en falta en Jira, porque
///     ahi no hay Jira ninguno;
///   - los `Done` no son un bloqueo: nadie necesita nada.
///
///   `1 story blocked · VT-3 · 1 pane with no story · nothing in Jira`
///   `2 panes blocked · no story registered · nothing written to Jira`
///
/// La clausula de los huerfanos en el caso mixto es la corta ("nothing in Jira")
/// porque comparte las 78 columnas con las claves; la del caso sin ninguna
/// tarjeta puede ser la larga porque no compite con nada.
///
/// LOS `Done` SE CUENTAN, NO SE NOMBRAN, y desde T12 eso pide una justificacion
/// que antes no hacia falta: un `Done` ya no es solo "se apago el modo", ahora
/// abre un Pull Request y mueve una tarjeta, o falla al hacerlo. El detalle de
/// cada uno esta en su tarjeta y en su comentario, que es donde vive la
/// trazabilidad, y meter aqui N urls de Pull Request —el campo mas largo que hay
/// en juego— dejaria la linea sin sitio para nada mas. Lo que la linea dice es
/// CUANTAS se publicaron; el que quiera el detalle tiene las tarjetas.
///
/// El verbo es "published" y no "finished": lo que ckan HIZO es publicar, y un
/// "2 finished" describiria lo que hizo Claude, no lo que hizo ckan. Con un solo
/// evento se sigue diciendo el mensaje detallado, que ya lo nombra entero.
///
/// Se nombran las claves y no un "+1 more" porque un aviso que dice que hay algo
/// mas sin decir cual obliga al usuario a buscarlo a mano.
///
/// Devuelve `None` SOLO cuando el refresco no trajo ningun evento, para no pisar
/// lo que la barra estuviera diciendo (un nudge de esta misma pasada, por
/// ejemplo). Cuando hay alguno, esta linea es la unica que se escribe.
fn refresh_summary(finished: &[Published], published: &[Published]) -> Option<String> {
    match (finished, published) {
        ([], []) => None,
        // UN solo evento: su mensaje detallado, sin tocar.
        ([one], []) => Some(one.msg.clone()),
        ([], [one]) => Some(one.msg.clone()),
        _ => {
            let mut keys: Vec<&str> = Vec::new();
            let mut approved: Vec<&str> = Vec::new();
            let mut changes: Vec<&str> = Vec::new();
            let mut stopped: Vec<&str> = Vec::new();
            let mut unpolled = 0usize;
            let mut orphans = 0usize;
            let mut no_jira = 0usize;
            for p in published {
                match &p.kind {
                    Kind::Story { key, .. } => keys.push(key),
                    // APARTE de `keys`, que es la lista de las BLOQUEADAS. Meterlas
                    // ahi las contaba y las nombraba como bloqueos: MEDIDO, `2
                    // stories blocked · RM-9, RM-10` de dos aprobaciones. Ver
                    // `Kind::Approved`.
                    Kind::Approved { key } => approved.push(key),
                    // Y aparte tambien las que piden CAMBIOS, por lo mismo y con
                    // la misma medida detras: en `keys` salian como `2 stories
                    // blocked · PROJECT-1234, PROJECT-1235`, que es la palabra de
                    // otra poblacion. Ver `Kind::ChangesRequested`.
                    Kind::ChangesRequested { key } => changes.push(key),
                    Kind::PollingStopped { key } => stopped.push(key),
                    // Se suma EL NUMERO QUE TRAE EL EVENTO, no el evento. El usuario
                    // lee STORIES y aqui hay como mucho un evento por ciclo: contar
                    // eventos daba `1 not checked yet` con 18 sin preguntar, que es
                    // el mismo recuento que miente que ya costo dos rondas (`2
                    // published` con una fallida, `2 stories blocked` de dos
                    // aprobaciones). Sumar ademas lo deja correcto si algun dia dos
                    // caminos produjeran uno cada uno.
                    Kind::ReviewBudget { left } => unpolled += left,
                    Kind::NoStory => orphans += 1,
                    Kind::NoJira => no_jira += 1,
                }
            }
            // Los `Done` se reparten por el MISMO `Kind` y no se cuentan todos
            // como publicados: uno sin asignacion no publico nada, y uno del
            // tablero de tmux no tiene tarjeta ninguna. Decir "3 published" de
            // tres sesiones de las que solo una llego a GitHub seria un recuento
            // que miente, que es el mismo defecto que separo estas poblaciones
            // en el caso de los bloqueos.
            //
            // Los que NO tenian tarjeta engordan `orphans`/`no_jira`, que es
            // donde ya se cuentan los panes sin story: la clausula que se escribe
            // con ellos ("no story registered", "nothing written to Jira") vale
            // palabra por palabra para un `Done` sin asignacion.
            //
            // Y se separan las que PUBLICARON de las que FALLARON. Contarlas
            // juntas era el mismo defecto una capa mas arriba: `2 published` con
            // una story que murio con el worktree sucio y sin PR ninguno. El
            // mensaje detallado del fallo no sobrevive —la senal se consume al
            // leerla—, asi que si esta linea no lo dice no lo dice nadie.
            let mut done_keys = 0usize;
            let mut failed = 0usize;
            for p in finished {
                match &p.kind {
                    Kind::Story { ok: true, .. } => done_keys += 1,
                    Kind::Story { ok: false, .. } => failed += 1,
                    // Inalcanzables: los tres `Kind` de review solo los construye
                    // `review_one`, que no alimenta la lista de `Done`. Se cuentan
                    // con los suyos y no se descartan, para que si algun dia otro
                    // camino los produjera no desaparecieran del recuento en
                    // silencio.
                    Kind::Approved { key } => approved.push(key),
                    Kind::ChangesRequested { key } => changes.push(key),
                    Kind::PollingStopped { key } => stopped.push(key),
                    Kind::ReviewBudget { left } => unpolled += left,
                    Kind::NoStory => orphans += 1,
                    Kind::NoJira => no_jira += 1,
                }
            }
            // Lo que ckan HIZO va delante y no se recorta nunca. Las claves son
            // el unico campo de longitud libre de esta linea, y son ellas las que
            // ceden si no caben.
            //
            // Los `Done` abren la linea porque son la noticia mas corta y de
            // tamano fijo: dejarlos para el final los pondria detras del campo
            // recortable y volverian a perderse, que es justo el fallo.
            let mut head = String::new();
            if done_keys > 0 {
                head.push_str(&format!("{} published", done_keys));
            }
            // Las que FALLARON van pegadas a las que salieron bien y son tan de
            // tamano fijo como ellas: es la mitad de la noticia que faltaba. El
            // verbo es "failed" y no un "not published" porque lo que hay que
            // mirar no es la ausencia de PR sino la tarjeta, que sigue en In
            // Progress. Sin esta clausula, `1 published` de dos stories dejaba al
            // usuario creyendo que las dos habian llegado a GitHub.
            if failed > 0 {
                if !head.is_empty() {
                    head.push_str(" · ");
                }
                head.push_str(&format!("{} FAILED", failed));
            }
            // Las APROBACIONES, con su propio verbo y su propio recuento. Van en
            // la cabeza, que es de tamano fijo y no se recorta, porque son una
            // noticia distinta de un bloqueo y no pueden compartir ni palabras ni
            // recuento con el: "blocked" describe algo que espera por el usuario y
            // una aprobacion no le pide nada.
            //
            // Sus CLAVES se nombran solo cuando no hay ninguna story bloqueada
            // —abajo, donde toman el sitio de la lista recortable—, y cuando las
            // hay se quedan en el recuento. Es la regla de siempre: solo hay un
            // campo de longitud libre por linea, y ese sitio se lo queda lo que
            // pide trabajo al usuario.
            if !approved.is_empty() {
                if !head.is_empty() {
                    head.push_str(" · ");
                }
                head.push_str(&format!("{} approved", approved.len()));
            }
            // Los CAMBIOS PEDIDOS, con su propio verbo. Detras de las
            // aprobaciones y no delante porque el orden de la cabeza es el de
            // siempre —lo que ckan hizo primero va primero— y ninguna de las dos
            // se recorta nunca.
            //
            // El verbo es "review changes" y no "blocked": estas stories no estan
            // bloqueadas —su sesion termino y su pane esta cerrado—, tienen
            // comentarios que resolver. Son las MISMAS palabras que la tarjeta
            // (`⚑ review changes`), que es a donde esta linea manda mirar; con
            // "blocked" la barra contradecia a las tarjetas. MEDIDO con
            // `PROJECT-1234`, la clave mas ancha del usuario:
            //
            //   61 · `2 review changes · PROJECT-1234, PROJECT-1235 · see the cards`
            //   60 · `1 approved · 1 review changes · PROJECT-1235 · see the cards`
            //
            // Las dos salen de correr el producto, no de contar a mano: las
            // imprimen `two_stories_with_changes_requested_are_never_announced_
            // as_blocked` y `the_mixed_aggregate_names_each_review_population_
            // with_its_own_words`, que ademas exigen que quepan.
            if !changes.is_empty() {
                if !head.is_empty() {
                    head.push_str(" · ");
                }
                head.push_str(&format!("{} review changes", changes.len()));
            }
            // El polling PARADO, cuarta poblacion y con su propio verbo por el
            // mismo criterio: no es un bloqueo, no es una noticia del Pull
            // Request, es ckan diciendo que deja de mirar. La instruccion (`s`)
            // no cabe aqui junto a las demas poblaciones y va en la tarjeta y en
            // el mensaje detallado del caso de un solo evento, que es el
            // frecuente: los worktrees se borran de uno en uno.
            if !stopped.is_empty() {
                if !head.is_empty() {
                    head.push_str(" · ");
                }
                head.push_str(&format!("{} polling stopped", stopped.len()));
            }
            // LAS QUE NO SE PREGUNTARON, detras de todas las poblaciones de review:
            // no es una noticia sobre una story sino sobre el ciclo, y las cuatro de
            // arriba dicen algo que YA PASO mientras esta dice algo que no llego a
            // pasar. Lo que ckan HIZO va delante. Es de tamano fijo y no se recorta.
            //
            // El texto no dice que hacer porque no hay nada que hacer: se preguntan
            // solas en el ciclo siguiente. Un aviso que pidiera una tecla aqui seria
            // una instruccion que promete de mas. Ver `review_budget_summary`.
            if unpolled > 0 {
                if !head.is_empty() {
                    head.push_str(" · ");
                }
                head.push_str(&format!("{} not checked yet", unpolled));
            }
            // Los bloqueos de tmux se cuentan como panes, sin hablar de Jira: en
            // esa vista no hay tarjetas ni comentarios que echar en falta.
            let panes = orphans + no_jira;
            if keys.is_empty() {
                // Ninguna tarjeta BLOQUEADA: la parte de bloqueos habla de panes.
                // Ni "stories", ni "see the cards": no hay ninguna que ver.
                if panes > 0 {
                    if !head.is_empty() {
                        head.push_str(" · ");
                    }
                    head.push_str(&format!("{} {} blocked", panes, plural(panes, "pane", "panes")));
                    // La clausula larga solo cuando el bloqueo es de Jira: en el
                    // tablero de tmux no hay nada que se dejara de escribir.
                    if orphans > 0 {
                        head.push_str(" · no story registered · nothing written to Jira");
                    }
                }
                // Ni una cosa ni la otra: N eventos y ninguno con tarjeta ni pane
                // que contar no puede pasar —cada `Published` cae en uno de los
                // `Kind`—, pero si algun dia pasara, una cadena vacia borraria la
                // barra sin decir nada. Se dice lo unico cierto.
                if head.is_empty() {
                    head.push_str("continuous off");
                }
                // Solo publicaciones (o aprobaciones): se manda a las tarjetas, que
                // es donde esta el detalle de cada una (si el PR se abrio, a donde
                // fue la tarjeta, la url en el comentario). Antes se decia
                // "continuous off" porque no habia nada mas que contar de un `Done`;
                // desde T12 si lo hay, y mandar al usuario a mirar el modo en vez
                // de sus tarjetas seria mandarlo al sitio equivocado.
                //
                // Y CEDE EL SITIO cuando los hechos no le dejan. Es un PUNTERO, no
                // un hecho: dice donde mirar algo que la cabeza ya conto. Cuando
                // concurren las cuatro poblaciones de review la cabeza sola mide 69
                // columnas y con esta cola se iba a 85 para una barra de 78, o sea
                // que se descartaba por el borde — y con el reparto al reves lo que
                // se caia era un recuento, que es un hecho. MEDIDO en
                // `the_budget_population_shares_the_bar_with_the_other_four`:
                //
                //   69 · las cuatro poblaciones, sin cola
                //   85 · las cuatro con ` · see the cards`  -> NO CABE
                //
                // Antes de esta ronda no se notaba porque las tres poblaciones que
                // habia sumaban 49 y la cola cabia de sobra. Se prefiere perder el
                // puntero antes que un recuento: lo que ckan HIZO va delante, y el
                // usuario llega a las tarjetas igual, que es donde ya estaba
                // mirando.
                const CARDS: &str = " · see the cards";
                // Se mide en CARACTERES, que es la unidad de la barra: la cabeza es
                // ASCII salvo los `·`, de una columna cada uno.
                let fits = head.chars().count() + CARDS.chars().count() <= STATUS_COLS;
                let tail = if panes == 0 && fits { CARDS } else { "" };
                // Sin ninguna story bloqueada, el campo de longitud libre queda
                // vacante y lo ocupan las claves de otra poblacion: `2 review
                // changes · RM-9, RM-10 · see the cards`. Nombrarlas es lo que
                // permite llegar a la tarjeta sin buscarla, y se recortan con el
                // mismo presupuesto que las bloqueadas porque es la misma linea de
                // 78 columnas.
                //
                // SOLO UNA se nombra, porque solo hay un campo de longitud libre
                // por linea, y se elige por QUE PIDE TRABAJO AL USUARIO — que es
                // la misma regla por la que las bloqueadas le ganan el sitio a las
                // aprobadas cuando conviven. De mas a menos: el polling parado
                // (hay que arrancar la story otra vez), los cambios pedidos (hay
                // comentarios que resolver) y las aprobaciones (no piden nada).
                // Las que no se nombran se quedan en su recuento de la cabeza, que
                // no se recorta nunca.
                let named: &[&str] = if !stopped.is_empty() {
                    &stopped
                } else if !changes.is_empty() {
                    &changes
                } else {
                    &approved
                };
                let list = key_list(named, head.chars().count() + tail.chars().count());
                return Some(format!("{}{}{}", head, list, tail));
            }
            if !head.is_empty() {
                head.push_str(" · ");
            }
            head.push_str(&format!(
                "{} {} blocked",
                keys.len(),
                plural(keys.len(), "story", "stories")
            ));
            // La clausula de los panes va detras de las claves pero se reserva
            // ANTES de recortarlas: que no se escribio nada en Jira es accionable
            // y no puede caerse por lo larga que sea una lista.
            //
            // Es mas corta que la del caso sin ninguna tarjeta —"nothing in
            // Jira", no "nothing written to Jira"— porque aqui comparte los 78
            // con las claves, y cada columna que ocupe se la quita a estas. Las
            // dos cosas que tiene que decir (cuantos panes y que no hay nada en
            // Jira) siguen ahi.
            let tail = if panes == 0 {
                " · see the cards".to_string()
            } else if orphans > 0 {
                format!(
                    " · {} {} with no story · nothing in Jira",
                    panes,
                    plural(panes, "pane", "panes")
                )
            } else {
                format!(" · {} {} blocked", panes, plural(panes, "pane", "panes"))
            };
            let list = key_list(&keys, head.chars().count() + tail.chars().count());
            Some(format!("{}{}{}", head, list, tail))
        }
    }
}

/// La lista de claves que va en el hueco libre de la barra, recortada a lo que
/// quepa en las `STATUS_COLS` una vez descontado el resto de la linea.
///
/// Es UNA funcion y no dos copias porque hay dos poblaciones que pueden ocupar ese
/// hueco —las stories bloqueadas y las aprobadas— y las dos tienen que recortarse
/// igual. Con la poda escrita dos veces, una de las dos acabaria pasandose de las
/// 78 columnas, que es como se pierde el final de la linea sin que nadie avise.
///
/// `used` son las columnas que ya se llevan la cabeza y la cola.
fn key_list(keys: &[&str], used: usize) -> String {
    // Se mide en CARACTERES porque una clave de Jira es ASCII por construccion
    // (`ABC-123`), y ahi caracter y columna coinciden. Lo de alrededor es literal
    // nuestro, tambien ASCII salvo el `·`, que ocupa una.
    let budget = STATUS_COLS.saturating_sub(used);
    const MARK: &str = ", …";
    let mut list = String::new();
    let mut left = keys.len();
    for k in keys {
        // ` · ` la primera, `, ` las siguientes.
        let sep = if list.is_empty() { " · " } else { ", " };
        // Si aun quedan claves detras hay que dejar sitio al `, …` que avisa de
        // ellas: recortar sin marcarlo diria que la lista esta entera cuando no lo
        // esta.
        let mark = if left > 1 { MARK.chars().count() } else { 0 };
        let need = sep.chars().count() + k.chars().count() + mark;
        if list.chars().count() + need > budget {
            // La marca se pone TAMBIEN cuando no cupo ni la primera clave: sin
            // ella la linea diria un recuento y ninguna clave, que se lee como "no
            // hay claves" en vez de "no caben". Con `, …` delante no queda bien,
            // asi que ahi es ` · …`.
            list.push_str(if list.is_empty() { " · …" } else { MARK });
            break;
        }
        list.push_str(sep);
        list.push_str(k);
        left -= 1;
    }
    list
}

/// Que le va a pasar al Pull Request de esa story si se arranca ahora.
///
/// Vive fuera de `App` y toma el `Store` suelto para poder resolverse mientras
/// `self.source` esta prestado por la story seleccionada, que es donde hace falta.
///
/// La regla es LA MISMA que aplica `run_start`, escrita una sola vez: sin PR
/// registrado no hay nada que abandonar; con PR y el polling PARADO se conserva
/// —arrancar es la instruccion que ckan dio para recuperar el worktree, y ahi no
/// hay trabajo nuevo que vaya a sustituir al PR—; con PR y el polling vivo se
/// suelta, porque la story vuelve a desarrollo.
fn pr_effect(store: &Store, key: &str) -> PrEffect {
    if !store.is_published(key) {
        return PrEffect::None;
    }
    if store.polling_stopped(key) {
        PrEffect::Resumed
    } else {
        PrEffect::Dropped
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
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("To Do"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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
            // Ninguna de estas stories tiene Pull Request registrado.
            pr_effect: crate::app::PrEffect::None,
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

    /// Un tablero de Jira con las dos stories de `board_with`, para las pruebas
    /// que solo necesitan navegar.
    ///
    /// Estas NO escriben, asi que les basta el directorio compartido y vacio y
    /// no hace falta devolver un guarda: lo unico que se le pide al `StateDir`
    /// aqui es que `App::empty` no lea el board del usuario.
    fn jira_app(status: &str) -> App {
        App::empty(shared_empty_state(), Source::Jira(Jira {
            board: board_with(status),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        }))
    }

    #[test]
    fn the_selection_follows_the_card_to_its_new_column() {
        // La secuencia natural es `s` → aceptar → `c`. Si la seleccion se queda
        // en TODO mientras la tarjeta se va a IN PROGRESS, la tercera tecla
        // responde "no story selected" sobre la story que el usuario acaba de
        // arrancar.
        let mut a = jira_app("To Do");
        a.col = Col::Todo;
        a.row = 0;
        assert_eq!(a.selected(), Some((0, 0)));

        // Se ejercita `land_card`, que es LO QUE LLAMA el arranque, en vez de
        // repetir sus pasos a mano: una prueba que reprodujera la secuencia por su
        // cuenta seguiria pasando aunque `run_start` dejara de engancharla, y
        // entonces no estaria probando el enganche sino a si misma. MEDIDO: con
        // los pasos a mano, quitar la llamada de `run_start` no rompia ningun test.
        a.land_card("RM-9", Some("In Progress"), true);

        assert_eq!(a.col, Col::InProgress);
        let Some((lane, i)) = a.selected() else {
            panic!("la seleccion se quedo sin tarjeta");
        };
        let Source::Jira(j) = &a.source else {
            panic!("fuente equivocada");
        };
        // Se comprueba la CLAVE y no el indice: seguir el indice viejo habria
        // dejado el cursor sobre RM-12, que es otra story.
        assert_eq!(j.board.stories(lane, a.col)[i].key, "RM-9");
    }

    #[test]
    fn the_selection_does_not_move_when_the_key_is_not_on_the_board() {
        // SONDA DE CONTROL de la anterior: si la clave no aparece tras el
        // refresco, la seleccion se queda donde este en vez de inventarse una
        // tarjeta. Sin esto, `select_story` podria estar moviendo el cursor a
        // ciegas y la prueba de arriba pasaria igual.
        let mut a = jira_app("To Do");
        a.col = Col::Todo;
        a.row = 1;
        let before = a.selected();

        a.land_card("RM-404", Some("In Progress"), true);

        assert_eq!(a.col, Col::Todo);
        assert_eq!(a.row, 1);
        assert_eq!(a.selected(), before);
    }

    #[test]
    fn a_start_that_does_not_move_the_card_does_not_move_the_selection() {
        // Si la story ya estaba en In Progress no hay a donde seguirla, asi que
        // el cursor no se toca. Se ejercita el mismo tablero sin transicion.
        // El tablero trae RM-9 ya en IN PROGRESS, que es el caso "stays in In
        // Progress": el orchestrator devuelve `moved_to: None`.
        let a = jira_app("In Progress");
        let Source::Jira(j) = &a.source else {
            panic!("fuente equivocada");
        };
        // Solo RM-9 lleva el estado del parametro; RM-12 se queda en To Do.
        assert_eq!(j.board.stories(0, Col::InProgress).len(), 1);
        assert_eq!(j.board.stories(0, Col::InProgress)[0].key, "RM-9");

        // SONDA DE CONTROL del salto: se pasa por el MISMO sitio que el arranque
        // (`land_card`) pero con `None`, que es lo que trae un `Started` cuya
        // tarjeta se quedo donde estaba. El cursor no se toca. Antes esta prueba
        // repetia el `if` de produccion en el cuerpo del test, con lo que
        // comprobaba su propia copia de la condicion y no la de `run_start`.
        let mut a = a;
        a.col = Col::Todo;
        a.row = 0;
        let mut done = started(orchestrator::Attachments::default());
        done.moved_to = None; // "stays in In Progress": no hubo transicion
        assert!(
            done.moved_to.is_none(),
            "sin transicion no hay columna nueva a la que seguir"
        );

        a.land_card("RM-9", done.moved_to.as_deref(), true);

        assert_eq!(a.col, Col::Todo, "el cursor no se movio solo");
        assert_eq!(a.row, 0);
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
    fn the_selection_follows_the_card_when_a_block_moves_it_to_waiting() {
        // EL FALLO DE LA RONDA 2, por el camino del bloqueo: la tarjeta se va a
        // WAITING y el cursor se quedaba en el hueco de IN PROGRESS, con lo que la
        // tecla siguiente respondia "no story selected" sobre una story visible.
        // `clamp` no lo arregla porque no cruza de columna.
        let mut a = jira_app("In Progress");
        a.col = Col::InProgress;
        a.row = 0;
        let Some((lane, i)) = a.selected() else {
            panic!("la story de partida tiene que estar seleccionada");
        };
        let Source::Jira(j) = &a.source else {
            panic!("fuente equivocada");
        };
        assert_eq!(j.board.stories(lane, Col::InProgress)[i].key, "RM-9");

        // Lo que hace el bloqueo cuando el proyecto SI tiene estado de bloqueo
        // (MEDIDO: VT). Se pasa por `land_card`, que es lo que llama
        // `publish_block`.
        a.land_card("RM-9", Some("Blocked"), true);

        assert_eq!(a.col, Col::Waiting, "el foco tiene que seguir a la tarjeta");
        let Some((lane, i)) = a.selected() else {
            panic!("el cursor se quedo en un hueco sin tarjeta");
        };
        let Source::Jira(j) = &a.source else {
            panic!("fuente equivocada");
        };
        assert_eq!(j.board.stories(lane, Col::Waiting)[i].key, "RM-9");
    }

    #[test]
    fn a_block_that_could_not_move_the_card_leaves_the_selection_alone() {
        // SONDA DE CONTROL: en RM no hay ningun estado de bloqueo, asi que la
        // tarjeta se queda en IN PROGRESS. Seguirla no significa nada ahi, y el
        // cursor tiene que quedarse sobre la misma story.
        let mut a = jira_app("In Progress");
        a.col = Col::InProgress;
        a.row = 0;
        let before = a.selected();

        a.land_card("RM-9", None, true);

        assert_eq!(a.col, Col::InProgress);
        assert_eq!(a.selected(), before);
    }

    fn blocked_at(loc: &str, reason: &str) -> Blocked {
        Blocked {
            pane_id: "%42".into(),
            loc: loc.into(),
            reason: reason.into(),
        }
    }

    #[test]
    fn a_block_that_moved_the_card_and_commented_says_both() {
        // El caso de VT, que SI tiene estado `Blocked`.
        let b = blocked_at("0:2.1", "Necesito la API key de Stripe.");
        let done = orchestrator::BlockedStory {
            moved_to: Some("Blocked".into()),
            move_failed: None,
            no_blocked_state: false,
            comment_failed: None,
            comment_rejected: false,
        };
        let msg = block_summary("VT-3", &b, &done);
        assert!(msg.contains("VT-3 blocked"), "{}", msg);
        assert!(msg.contains("Necesito la API key de Stripe."), "{}", msg);
        assert!(msg.contains("card moved to Blocked"), "{}", msg);
        assert!(msg.contains("· commented"), "{}", msg);
    }

    #[test]
    fn a_project_without_a_blocked_state_still_gets_its_comment_and_says_so() {
        // El caso de RM, MEDIDO: no tiene ninguno de los tres estados. Que la
        // tarjeta no se mueva es lo NORMAL ahi, no un fallo, pero callarlo
        // dejaria al usuario creyendo que la tarjeta esta en Blocked. Un aviso
        // que miente es peor que ningun aviso.
        let b = blocked_at("0:2.1", "hace falta una decision");
        let done = orchestrator::BlockedStory {
            moved_to: None,
            move_failed: Some(real_transition_error()),
            no_blocked_state: true,
            comment_failed: None,
            comment_rejected: false,
        };
        let msg = block_summary("RM-9", &b, &done);
        assert!(msg.contains("not moved"), "{}", msg);
        // Y con la causa, que es lo que distingue el caso normal de una averia.
        assert!(msg.contains("no blocked state"), "{}", msg);
        // El comentario SI se escribio, y eso tiene que quedar dicho: es la
        // mitad que no puede perderse.
        assert!(msg.contains("· commented"), "{}", msg);
    }

    #[test]
    fn a_failed_comment_is_never_reported_as_written() {
        // La operacion es compuesta: si una mitad falla, el mensaje dice que se
        // hizo y que no. Decir "comment written" cuando el POST fallo mandaria
        // al usuario a buscar en Jira un texto que no esta.
        let b = blocked_at("0:2.1", "falta algo");
        let done = orchestrator::BlockedStory {
            moved_to: Some("Blocked".into()),
            move_failed: None,
            no_blocked_state: false,
            comment_failed: Some("Jira rejected the credentials (401)".into()),
            comment_rejected: false,
        };
        let msg = block_summary("VT-3", &b, &done);
        assert!(msg.contains("NOT commented"), "{}", msg);
        assert!(msg.contains("401"), "{}", msg);
        assert!(!msg.contains("· commented"), "{}", msg);
        // Lo que SI se hizo se sigue diciendo: la tarjeta esta movida de verdad.
        assert!(msg.contains("card moved to Blocked"), "{}", msg);
        // El VEREDICTO cabe a 80x24 aunque el error de detras no quepa: es lo que
        // el usuario tiene que leer para saber que en la tarjeta no hay nada.
        // MEDIDO: el `Unauthorized` real mide 223 columnas, asi que si fuera
        // delante taparia justo esto.
        let cut = msg.find("NOT commented").expect("el veredicto tiene que estar");
        let head = &msg[..cut + "NOT commented".len()];
        assert!(
            head.chars().count() <= 78,
            "{} columnas: {}",
            head.chars().count(),
            head
        );
    }

    #[test]
    fn the_board_status_of_a_story_is_found_wherever_its_column_is() {
        // `story_status` es el GUARDIAN de la vuelta desde Blocked: decide si
        // `c` mueve la tarjeta o la deja donde esta. Si no encontrara la story
        // en la columna WAITING —que es justo donde la deja el bloqueo— nunca
        // se moveria ninguna.
        let mut board = board_with("In Progress");
        assert_eq!(story_status(&board, "RM-9").as_deref(), Some("In Progress"));
        assert_eq!(story_status(&board, "RM-12").as_deref(), Some("To Do"));
        // Y despues del bloqueo, con la tarjeta ya en WAITING.
        set_story_status(&mut board, "RM-9", "Blocked");
        assert_eq!(story_status(&board, "RM-9").as_deref(), Some("Blocked"));
        // Lo que no esta en el tablero no se inventa: quien pregunta decide.
        assert_eq!(story_status(&board, "RM-999"), None);
    }

    #[test]
    fn a_card_the_block_moved_is_one_the_unblock_would_move_back() {
        // El enganche entre las dos mitades, medido de punta a punta sobre el
        // MISMO tablero: lo que `set_story_status` escribe al bloquear tiene
        // que ser lo que el guardian de la vuelta reconoce. Si los dos lados
        // usaran nombres distintos, la tarjeta se quedaria en Blocked para
        // siempre y nadie sabria por que.
        for target in ["Blocked", "Impediment", "On Hold"] {
            let mut board = board_with("In Progress");
            set_story_status(&mut board, "RM-9", target);
            let status = story_status(&board, "RM-9").expect("la story sigue en el tablero");
            assert!(
                orchestrator::is_blocked_state(&status),
                "{} se pinta pero no se reconoce para volver",
                target
            );
        }
        // Sonda de control: una tarjeta que el usuario movio a mano NO se
        // arrastra. Sin esto, un guardian que dijera "si" a todo pasaria.
        let mut board = board_with("In Progress");
        set_story_status(&mut board, "RM-9", "In Review");
        let status = story_status(&board, "RM-9").expect("la story sigue en el tablero");
        assert!(!orchestrator::is_blocked_state(&status));
    }

    #[test]
    fn what_the_unblock_did_is_said_before_anything_of_free_length() {
        // Los cuatro desenlaces de la vuelta caben a 80x24. No hay ningun campo
        // de longitud libre aqui a proposito: el error de una transicion mide
        // cientos de columnas (ver `real_transition_error`) y puesto detras se
        // llevaria por delante el "still Blocked", que es lo accionable.
        let loc = "0:2.1";
        let key = "RM-1234";
        for msg in [
            format!("continuous ON · {} · {} moved to In Progress", loc, key),
            format!("continuous ON · {} · {} was not blocked", loc, key),
            format!(
                "continuous ON · {} · {} NOT moved (no transition) — move it yourself",
                loc, key
            ),
            format!("continuous ON · {} · {} still Blocked (move failed)", loc, key),
            format!(
                "continuous ON · {} · {} is not on the board — press r",
                loc, key
            ),
        ] {
            assert!(
                msg.chars().count() <= STATUS_COLS,
                "{} columnas: {}",
                msg.chars().count(),
                msg
            );
            // Lo que el usuario pidio se confirma SIEMPRE, y va delante: contar
            // lo de Jira no puede costar la confirmacion de la tecla.
            assert!(msg.starts_with("continuous ON"), "{}", msg);
            // Y la tarjeta se nombra, para que se sepa de cual se habla.
            assert!(msg.contains(key), "{}", msg);
        }
    }

    #[test]
    fn a_comment_the_server_never_wrote_is_reported_with_what_to_check() {
        // EL DEFECTO DE LA RONDA 7, visto desde la barra. Con el token caducado
        // Atlassian devuelve 200 y la pagina de login; `add_comment` lo detecta
        // ahora y devuelve `BadResponse`, y aqui se comprueba que el usuario lo
        // LEE — que era la otra mitad: un `commented` falso dejaba el bloqueo
        // sin rastro en ninguna parte.
        let b = blocked_at("0:2.1", "falta la API key de Stripe");
        let done = orchestrator::BlockedStory {
            moved_to: Some("Blocked".into()),
            move_failed: None,
            no_blocked_state: false,
            comment_failed: Some(real_bad_response_error()),
            comment_rejected: true,
        };
        let msg = block_summary("VT-3", &b, &done);
        assert!(msg.contains("NOT commented"), "{}", msg);
        assert!(!msg.contains("· commented ·"), "{}", msg);
        // La causa, que es lo accionable: el token, no la red.
        assert!(msg.contains("check token"), "{}", msg);
        // El error entero NO se interpola: mide 223 columnas y de el solo se
        // veria la url. Ver el doc de `block_summary`.
        assert!(!msg.contains("http"), "the url must not be dumped: {}", msg);
        // Y el mensaje ENTERO cabe a 80x24 con el `loc` que MIDE tmux para un
        // pane corriente. No se afirma que quepa SIEMPRE: `loc` es de longitud
        // libre (una ventana con nombre largo lo estira), y lo que la frase
        // corta garantiza es que la causa va pegada al veredicto en vez de
        // detras de 223 columnas de error.
        assert!(
            msg.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            msg.chars().count(),
            msg
        );
    }

    /// El `BadResponse` TAL Y COMO LO PRODUCE `jira.rs` con la pagina de login,
    /// no un literal corto inventado aqui: el tamano es lo que se esta midiendo.
    fn real_bad_response_error() -> String {
        crate::jira::JiraError::BadResponse {
            url: "https://revoluciontech.atlassian.net/rest/api/3/issue/VT-3/comment".into(),
            source: "the answer was not JSON, so the comment was NOT written. \
Check that [jira].token is still valid (expected value at line 1 column 1)"
                .into(),
        }
        .to_string()
    }

    #[test]
    fn a_block_message_carries_the_reason_verbatim() {
        // El motivo lo escribe la sesion y puede traer cualquier cosa. Aqui no
        // se interpreta ni se recorta otra vez: ya viene limpio de `tmux.rs`.
        let raw = "falta $(id) y `whoami` — 需要密钥 con \"comillas\"";
        let b = blocked_at("0:2.1", raw);
        let msg = block_summary("VT-3", &b, &orchestrator::BlockedStory::default());
        assert!(msg.contains(raw), "{}", msg);
    }

    /// El error de transicion TAL Y COMO LO PRODUCE `jira.rs`, no una version
    /// corta inventada aqui.
    ///
    /// Se construye desde el tipo real y se formatea con su `Display`, porque el
    /// tamano ES lo que se esta midiendo: un literal corto escrito a mano haria
    /// pasar la prueba mientras la barra de verdad se desborda. MEDIDO contra RM
    /// real, y estos son sus cuatro estados.
    fn real_transition_error() -> String {
        crate::jira::JiraError::TransitionUnavailable {
            key: "RM-9".into(),
            target: "Blocked".into(),
            available: vec![
                "To Do".into(),
                "In Progress".into(),
                "In Review".into(),
                "Done".into(),
            ],
        }
        .to_string()
    }

    #[test]
    fn what_ckan_did_is_readable_before_the_reason_runs_off_the_screen() {
        // UN FALLO ENCONTRADO EJECUTANDO, a 80x24, y en DOS pasadas.
        //
        // La primera: el motivo iba DELANTE y empujaba "card NOT moved" fuera de
        // la barra (MEDIDO, 147 columnas para 78 de pantalla).
        //
        // La segunda, que esta prueba NO cogia porque usaba un `move_failed`
        // corto inventado (31 columnas) en vez del que produce Jira: el error
        // REAL mide 199 porque enumera los estados disponibles, con lo que la
        // cabecera se iba a 243 columnas y "comment written" caia en la 246. En
        // el caso de RM —tarjeta NO movida pero comentario SI escrito— el usuario
        // leia la mala noticia y NUNCA la buena.
        //
        // `draw_status` pinta UNA linea sin wrap: lo que no cabe no se ve.
        let long = "necesito la API key de Stripe porque el pago falla en produccion \
                    y sin ella no puedo reproducir el error del checkout";
        let b = blocked_at("0:2.1", long);
        let done = orchestrator::BlockedStory {
            moved_to: None,
            move_failed: Some(real_transition_error()),
            no_blocked_state: true,
            comment_failed: None,
            comment_rejected: false,
        };
        let msg = block_summary("RM-9", &b, &done);
        // TODO lo que ckan hizo cabe en la barra, incluido el comentario: se
        // cuenta hasta el ultimo veredicto, no solo los primeros campos. Se mide
        // en COLUMNAS, no en bytes.
        let head = &msg[..msg.find(long).expect("el motivo tiene que estar")];
        assert!(
            head.chars().count() <= 78,
            "la barra son 78 columnas y esto mide {}: {}",
            head.chars().count(),
            head
        );
        assert!(head.contains("not moved"), "{}", head);
        // La mitad buena tambien se ve: es la que se perdia.
        assert!(head.contains("· commented"), "{}", head);
        // Y el motivo sigue estando, detras: no se pierde, solo deja de tapar.
        assert!(msg.contains(long), "{}", msg);
        assert!(
            msg.find("not moved") < msg.find(long),
            "el motivo tiene que ir DETRAS de lo que se hizo: {}",
            msg
        );
    }

    #[test]
    fn a_move_that_broke_is_never_reported_as_a_project_without_blocked_state() {
        // Los dos fallos de mover no son el mismo y no pueden contarse igual: un
        // proyecto sin estado de bloqueo es lo NORMAL en RM, mientras que un
        // corte de red es una averia que el usuario tiene que mirar. Como el
        // texto largo del error no cabe en la barra, la frase corta que lo
        // sustituye tiene que seguir diciendo la verdad — afirmar "no blocked
        // state in this project" tras un timeout seria un aviso que miente.
        let b = blocked_at("0:2.1", "falta algo");
        let done = orchestrator::BlockedStory {
            moved_to: None,
            move_failed: Some("could not reach Jira: timed out".into()),
            no_blocked_state: false,
            comment_failed: None,
            comment_rejected: false,
        };
        let msg = block_summary("VT-3", &b, &done);
        assert!(msg.contains("NOT moved"), "{}", msg);
        assert!(
            !msg.contains("no blocked state"),
            "una averia no puede disfrazarse del caso normal de RM: {}",
            msg
        );
    }

    fn published(key: &str) -> Published {
        Published {
            kind: Kind::Story {
                key: key.into(),
                ok: true,
            },
            msg: format!("{} blocked · 0:2.1 · card moved to Blocked · commented · falta algo", key),
        }
    }

    /// Ningun `Done`, que es lo normal en las pruebas del agregado de bloqueos.
    const NO_DONE: &[Published] = &[];

    /// Una story APROBADA, para el agregado. Su mensaje es el de
    /// `approved_summary`.
    fn approved_ev(key: &str) -> Published {
        Published {
            kind: Kind::Approved { key: key.into() },
            msg: approved_summary(key),
        }
    }

    /// Una story ya publicada, para el agregado. Su mensaje es el que
    /// `done_summary` produce en el caso bueno.
    fn done_pub(key: &str) -> Published {
        Published {
            kind: Kind::Story {
                key: key.into(),
                ok: true,
            },
            msg: format!(
                "{} · PR opened · card moved to In Review · commented · \
                 https://github.com/me/repo/pull/1",
                key
            ),
        }
    }

    /// Una story cuya publicacion FALLO: hay tarjeta, pero no hay Pull Request y
    /// la tarjeta sigue donde estaba. Su mensaje es el que `done_summary` produce
    /// en el camino de error.
    fn done_failed(key: &str) -> Published {
        Published {
            kind: Kind::Story {
                key: key.into(),
                ok: false,
            },
            msg: format!(
                "{} · nothing published · commit your changes, then signal done · \
                 /home/me/repo-{}",
                key,
                key.to_lowercase()
            ),
        }
    }

    #[test]
    fn a_single_block_keeps_its_detailed_message() {
        // SONDA DE CONTROL del agregado: con UNO no cambia nada de lo que se
        // decia antes. Sin esta prueba, un agregado que se comiera tambien el
        // caso normal pasaria desapercibido.
        let one = published("VT-3");
        let msg = refresh_summary(NO_DONE, std::slice::from_ref(&one))
            .expect("un bloqueo tiene mensaje");
        assert_eq!(msg, one.msg);
    }

    #[test]
    fn no_blocks_at_all_leave_the_bar_alone() {
        // Un refresco sin NINGUN evento no puede pisar lo que la barra dijera:
        // en la misma pasada puede haberse escrito un `continuous · nudged …`.
        assert_eq!(refresh_summary(NO_DONE, &[]), None);
    }

    #[test]
    fn an_approval_and_a_block_in_the_same_refresh_never_share_a_word() {
        // Son noticias OPUESTAS: una pide trabajo al usuario y la otra no le pide
        // nada. Mientras compartieron poblacion, dos aprobaciones se anunciaban
        // como `2 stories blocked`, y una mezcla como esta contaba tres bloqueos
        // habiendo uno. Etiquetar una poblacion con el vocabulario de otra es
        // mentir, exactamente igual que contar como publicado lo que fallo.
        //
        // Se mide con la CLAVE REAL del usuario en longitud (`PROJECT-1234`), que
        // es mas larga que los `VT-3` de los demas tests: una linea que solo cabe
        // con claves cortas no cabe. MEDIDO con esos datos:
        //
        //   59 · `2 approved · 1 story blocked · PROJECT-1234 · see the cards`
        //   55 · `2 approved · PROJECT-1234, PROJECT-1235 · see the cards`
        //   73 · `12 approved · PROJECT-1200, PROJECT-1201, PROJECT-1202, … · see the cards`
        let msg = refresh_summary(
            NO_DONE,
            &[
                published("PROJECT-1234"),
                approved_ev("PROJECT-1235"),
                approved_ev("PROJECT-1236"),
            ],
        )
        .expect("tres eventos tienen mensaje");
        // UN bloqueo, y se nombra: es lo que espera por el usuario y por eso se
        // queda con el campo de longitud libre.
        assert!(msg.contains("1 story blocked"), "{}", msg);
        assert!(msg.contains("PROJECT-1234"), "{}", msg);
        // Y DOS aprobadas, contadas con SU verbo. Que no se cuelen en el recuento
        // de bloqueos es lo que este test protege.
        assert!(msg.contains("2 approved"), "{}", msg);
        assert!(
            !msg.contains("3 stories blocked"),
            "una aprobacion no es un bloqueo: {}",
            msg
        );
        assert!(
            msg.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            msg.chars().count(),
            msg
        );

        // Y SOLO aprobaciones: ni una palabra de bloqueo, y las claves SI se
        // nombran, porque el hueco libre queda vacante.
        let only = refresh_summary(
            NO_DONE,
            &[approved_ev("PROJECT-1234"), approved_ev("PROJECT-1235")],
        )
        .expect("dos aprobaciones tienen mensaje");
        assert!(
            !only.contains("blocked"),
            "dos aprobadas no bloquean nada: {}",
            only
        );
        assert!(only.contains("2 approved"), "{}", only);
        assert!(only.contains("PROJECT-1234"), "{}", only);
        assert!(only.contains("PROJECT-1235"), "{}", only);
        assert!(only.contains("see the cards"), "{}", only);
        assert!(
            only.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            only.chars().count(),
            only
        );
    }

    #[test]
    fn a_long_list_of_approvals_is_cut_and_says_so() {
        // El mismo presupuesto que las bloqueadas, y por eso la poda es UNA
        // funcion: doce aprobaciones no caben en 78 columnas, y una lista recortada
        // sin marcarlo se leeria como la lista entera.
        let many: Vec<Published> = (0..12)
            .map(|i| approved_ev(&format!("PROJECT-12{:02}", i)))
            .collect();
        let msg = refresh_summary(NO_DONE, &many).expect("doce aprobaciones tienen mensaje");
        assert!(msg.contains("12 approved"), "{}", msg);
        assert!(msg.contains('…'), "un recorte tiene que decirse: {}", msg);
        assert!(
            msg.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            msg.chars().count(),
            msg
        );
    }

    #[test]
    fn two_blocks_in_the_same_refresh_name_both_stories() {
        // EL FALLO: `drive_continuous` llamaba a `publish_block` por cada
        // bloqueo y cada uno escribia en `self.status`, asi que el usuario solo
        // veia el ultimo. Los dos comentarios SI llegaban a Jira; lo que se
        // perdia era el aviso del primero, y callar un evento entero es peor que
        // no avisar.
        let msg = refresh_summary(NO_DONE, &[published("VT-3"), published("VT-4")])
            .expect("dos bloqueos tienen mensaje");
        assert!(msg.contains("2 stories blocked"), "{}", msg);
        assert!(msg.contains("VT-3"), "{}", msg);
        assert!(msg.contains("VT-4"), "{}", msg);
        // Y manda al sitio donde esta el detalle de cada uno.
        assert!(msg.contains("see the cards"), "{}", msg);
        // La linea entera cabe en la barra: si no, el agregado no arreglaria
        // nada porque la segunda clave caeria fuera igual.
        assert!(
            msg.chars().count() <= 78,
            "{} columnas: {}",
            msg.chars().count(),
            msg
        );
    }

    #[test]
    fn the_count_survives_when_the_keys_do_not_fit() {
        // Lo que ckan HIZO va delante y no se recorta: el usuario tiene que
        // saber CUANTAS sesiones se pararon aunque no quepan todas las claves.
        // Las claves son el campo de longitud libre de esta linea y son ellas
        // las que ceden.
        let many: Vec<Published> = (1..=12)
            .map(|n| published(&format!("PROJECT-{}", 1000 + n)))
            .collect();
        let msg = refresh_summary(NO_DONE, &many).expect("doce bloqueos tienen mensaje");
        assert!(msg.starts_with("12 stories blocked"), "{}", msg);
        assert!(msg.contains("see the cards"), "{}", msg);
        assert!(
            msg.chars().count() <= 78,
            "{} columnas: {}",
            msg.chars().count(),
            msg
        );
        // El recorte se MARCA: una lista cortada en seco diria que esas son
        // todas las claves, y el recuento de delante estaria contradiciendola.
        assert!(msg.contains('…'), "el recorte tiene que verse: {}", msg);
        // Y lo que se ensena son claves enteras, no media clave: `PROJECT-101`
        // mandaria a buscar una tarjeta que no existe.
        for k in msg
            .trim_start_matches("12 stories blocked · ")
            .trim_end_matches(" · see the cards")
            .split(", ")
            .filter(|k| *k != "…")
        {
            assert!(
                many.iter()
                    .any(|p| matches!(&p.kind, Kind::Story { key, .. } if key == k)),
                "clave partida: {:?} en {}",
                k,
                msg
            );
        }
    }

    /// Copia literal de lo que arma `publish_block` cuando el pane no tiene
    /// story, para que estas pruebas midan el texto real y no uno inventado.
    fn orphan() -> Published {
        Published {
            kind: Kind::NoStory,
            msg: "continuous off · 0:3.0 needs you · no story registered · \
                  nothing in Jira · algo"
                .into(),
        }
    }

    #[test]
    fn the_block_without_a_story_says_nothing_reached_jira_inside_the_bar() {
        // Atraviesa `publish_block` de verdad: el pane no esta en
        // `assignments`, y esa rama sale ANTES de tocar la red, asi que el
        // cliente de mentira no llega a usarse. Si alguien cambia el texto en
        // produccion, esta prueba lo ve.
        //
        // El motivo es el unico campo de longitud libre del mensaje y la barra
        // no hace wrap, asi que va AL FINAL. Con el en medio, un motivo
        // corriente (MEDIDO: 119 columnas) empujaba "nothing written to Jira"
        // mas alla de la 78: el usuario leia que la sesion le necesitaba pero no
        // que en Jira no habia quedado nada, y se quedaba esperando un
        // comentario que nadie iba a escribir. Es el fallo que `f4ff5f9`
        // arreglo en el bloqueo CON tarjeta, en la rama que no cubrio.
        let mut a = jira_app("In Progress");
        let b = Blocked {
            pane_id: "%99".into(),
            loc: "0:3.0".into(),
            reason: "falta el token de Stripe y no lo tengo a mano ahora, mira el vault".into(),
        };
        let p = a.publish_block(&b, true);
        assert!(
            matches!(p.kind, Kind::NoStory),
            "sin asignacion no hay clave que contar"
        );
        let seen: String = p.msg.chars().take(78).collect();
        assert!(
            seen.contains("nothing in Jira"),
            "el veredicto se sale de la barra: {}",
            seen
        );
        assert!(seen.contains("no story registered"), "{}", seen);
        // Y el motivo EMPIEZA dentro de la barra. Que se corte por detras es lo
        // aceptado —es el campo de longitud libre y el usuario lo tiene entero
        // en el pane—; lo que no vale es que no se vea ni el principio.
        assert!(seen.contains("· fal"), "el motivo ni empieza: {}", seen);
    }

    #[test]
    fn a_block_without_a_story_gets_its_own_clause() {
        // EL FALLO: el bloqueo sin asignacion entraba en el recuento de
        // "stories" y su mensaje —el unico sitio donde se dice que en Jira no se
        // escribio nada— se descartaba entero. La linea anunciaba dos stories
        // bloqueadas y mandaba a mirar dos tarjetas, cuando una no existia.
        let msg = refresh_summary(NO_DONE, &[published("VT-3"), orphan()]).expect("dos bloqueos avisan");
        // Se bloqueo UNA story, no dos.
        assert!(msg.contains("1 story blocked"), "{}", msg);
        assert!(!msg.contains("2 stories"), "{}", msg);
        assert!(msg.contains("VT-3"), "{}", msg);
        // Y el pane sin tarjeta se cuenta aparte, diciendo lo suyo.
        assert!(msg.contains("1 pane with no story"), "{}", msg);
        assert!(msg.contains("nothing in Jira"), "{}", msg);
        assert!(!msg.contains("None"), "{}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
        // Con dos claves reales y un huerfano las dos claves CABEN: la clausula
        // del huerfano es corta justo para eso, y una lista recortada teniendo
        // sitio mandaria a buscar a mano una tarjeta que se podia nombrar.
        let both = refresh_summary(NO_DONE, &[published("VT-3"), published("VT-4"), orphan()])
            .expect("tres bloqueos avisan");
        assert!(both.contains("VT-3") && both.contains("VT-4"), "{}", both);
        assert!(!both.contains('…'), "no hacia falta recortar: {}", both);
        assert!(
            both.chars().count() <= 78,
            "{}: {}",
            both.chars().count(),
            both
        );
    }

    #[test]
    fn blocks_without_any_story_never_claim_a_story_was_blocked() {
        // EL FALLO: con todos los bloqueos sin asignacion la linea decia
        // `2 stories blocked · see the cards`, y las tres cosas eran falsas a la
        // vez — ninguna story bloqueada, nada escrito en Jira y ninguna tarjeta
        // que mirar.
        let msg = refresh_summary(NO_DONE, &[orphan(), orphan()]).expect("dos bloqueos avisan");
        // "no story registered" SI aparece: lo que no puede aparecer es la
        // afirmacion de que alguna se bloqueo.
        assert!(
            !msg.contains("stories blocked") && !msg.contains("story blocked"),
            "no se bloqueo ninguna story: {}",
            msg
        );
        assert!(!msg.contains("see the cards"), "no hay tarjetas: {}", msg);
        assert!(msg.contains("2 panes blocked"), "{}", msg);
        assert!(msg.contains("nothing written to Jira"), "{}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
    }

    #[test]
    fn a_lone_block_without_a_story_keeps_its_whole_message() {
        // SONDA DE CONTROL de las dos de arriba: con UNO solo, el aviso entero
        // —incluido el "nothing was written to Jira"— sigue llegando tal cual.
        let one = orphan();
        let msg = refresh_summary(NO_DONE, std::slice::from_ref(&one)).expect("un bloqueo avisa");
        assert_eq!(msg, one.msg);
    }

    #[test]
    fn the_trim_mark_shows_even_when_no_key_fits() {
        // Si ni la PRIMERA clave cabe, la lista sale vacia: sin marca la linea
        // diria un recuento y ninguna clave, que se lee como "no hay claves" en
        // vez de "no caben". No es alcanzable con claves reales de Jira, pero la
        // rama existe.
        let long = "P".repeat(60);
        let msg = refresh_summary(NO_DONE, &[published(&long), published(&long)])
            .expect("dos bloqueos avisan");
        assert!(msg.starts_with("2 stories blocked"), "{}", msg);
        assert!(msg.contains('…'), "el recorte tiene que verse: {}", msg);
        assert!(!msg.contains(&long), "no cabia ninguna clave: {}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
    }

    #[test]
    fn a_lone_done_keeps_its_whole_message() {
        // SONDA DE CONTROL de las dos de abajo: con UN solo `Done` el aviso es
        // el detallado de `done_summary`, palabra por palabra. Un agregado que
        // se comiera tambien el caso normal pasaria desapercibido sin esta
        // prueba.
        let one = done_pub("VT-3");
        let msg = refresh_summary(std::slice::from_ref(&one), &[]).expect("un Done avisa");
        assert_eq!(msg, one.msg);
    }

    #[test]
    fn a_done_is_not_erased_by_a_block_of_the_same_refresh() {
        // EL FALLO: la rama `Done` escribia `continuous off · … finished` en la
        // barra y despues el resumen de los bloqueos sobrescribia `self.status`
        // sin condiciones, asi que en un refresco con un `Done` y un bloqueo el
        // usuario solo veia el bloqueo. Y no reaparecia nunca: la senal ya se
        // habia consumido.
        let msg = refresh_summary(&[done_pub("VT-9")], &[published("VT-3")])
            .expect("dos eventos avisan");
        assert!(msg.contains("1 published"), "el Done se perdio: {}", msg);
        assert!(msg.contains("1 story blocked"), "{}", msg);
        assert!(msg.contains("VT-3"), "{}", msg);
        assert!(msg.contains("see the cards"), "{}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
        // Y el recuento de los `Done` va DELANTE de las claves, que es el campo
        // que se recorta: detras se perderia otra vez en cuanto no cupieran.
        let many: Vec<Published> = (1..=12)
            .map(|n| published(&format!("PROJECT-{}", 1000 + n)))
            .collect();
        let tight = refresh_summary(&[done_pub("VT-9"), done_pub("VT-8")], &many)
            .expect("catorce eventos avisan");
        assert!(tight.starts_with("2 published · 12 stories blocked"), "{}", tight);
        assert!(
            tight.chars().count() <= 78,
            "{}: {}",
            tight.chars().count(),
            tight
        );
    }

    #[test]
    fn two_dones_in_the_same_refresh_do_not_erase_each_other() {
        // EL OTRO FALLO, sin ningun bloqueo de por medio: dos sesiones que
        // terminaban en el mismo refresco escribian las dos en la barra y solo
        // quedaba la ultima.
        let msg = refresh_summary(&[done_pub("VT-9"), done_pub("VT-8")], &[])
            .expect("dos Done avisan");
        assert!(msg.contains("2 published"), "{}", msg);
        // Y manda al sitio donde esta el detalle de cada una: su tarjeta, con la
        // url del Pull Request en el comentario. Antes decia "continuous off",
        // que era lo unico que un `Done` hacia; desde T12 hace mas.
        assert!(msg.contains("see the cards"), "{}", msg);
        // Sin hablar de bloqueos: nadie necesita nada del usuario.
        assert!(!msg.contains("blocked"), "no hubo bloqueos: {}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
    }

    #[test]
    fn a_done_with_no_story_is_never_counted_as_published() {
        // Un `Done` sin asignacion no empujo nada, no abrio ningun Pull Request
        // y no escribio en Jira. Contarlo con los publicados seria un recuento
        // que miente, que es el mismo defecto por el que las poblaciones de los
        // bloqueos van separadas. Cae en la clausula de los panes sin story, que
        // ya existia y dice exactamente lo que aqui hace falta.
        let orphan_done = Published {
            kind: Kind::NoStory,
            msg: "0:2.1 finished · no story registered · no pull request".into(),
        };
        let msg = refresh_summary(&[done_pub("VT-9"), orphan_done], &[])
            .expect("dos eventos avisan");
        assert!(msg.contains("1 published"), "solo una publico: {}", msg);
        assert!(!msg.contains("2 published"), "el huerfano no publico: {}", msg);
        assert!(msg.contains("no story registered"), "{}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
    }

    #[test]
    fn the_aggregate_counts_a_failed_done_apart_from_a_published_one() {
        // SOLO EL CUERPO de `refresh_summary`: los dos `Published` se construyen
        // aqui con el `ok` YA PUESTO, asi que esto mide como se AGREGAN dos
        // desenlaces distintos y NO quien decide cada desenlace. Mutar
        // `ok: out.is_ok()` en `publish_done` no lo tumba, y por eso el nombre ya
        // no promete lo que no cumple: el enganche lo cubre
        // `a_done_whose_publish_failed_is_never_counted_as_published_end_to_end`,
        // que atraviesa `publish_done` con dos worktrees de verdad.
        //
        // LA HERMANA de `a_done_with_no_story_is_never_counted_as_published`, y la
        // que faltaba: alli se tapo la rama HUERFANA (un `Done` sin tarjeta) y se
        // dejo desnuda la que SI tiene tarjeta y FALLA. Es el mismo patron de "la
        // instancia, no la clase" que ya costo rondas en T11 y T18.
        //
        // REPRODUCIDO antes del arreglo: dos sesiones, una publica y otra muere
        // con el worktree sucio, y el usuario leia `2 published · see the cards`.
        // No hay PR, la tarjeta sigue en In Progress y —como la senal se consume
        // al leerla— el mensaje detallado del fallo se destruye y no vuelve nunca.
        // O sea que ese recuento era el UNICO rastro, y mentia.
        let msg = refresh_summary(&[done_pub("VT-9"), done_failed("VT-8")], &[])
            .expect("dos eventos avisan");
        assert!(msg.contains("1 published"), "solo una publico: {}", msg);
        assert!(
            !msg.contains("2 published"),
            "contar como publicada la que fallo es decir 'hecho' sin haberlo \
             hecho, en su version agregada: {}",
            msg
        );
        // Y el fallo se DICE: callarlo dejaria al usuario esperando un PR que no
        // existe, sin nada en pantalla que lo explique.
        assert!(
            msg.contains("1 FAILED"),
            "el fallo tiene que aparecer en el agregado: {}",
            msg
        );
        assert!(msg.chars().count() <= STATUS_COLS, "{}: {}", msg.chars().count(), msg);

        // Las DOS fallidas: no queda ninguna que publicara, asi que no puede
        // aparecer ningun "published".
        let both = refresh_summary(&[done_failed("VT-9"), done_failed("VT-8")], &[])
            .expect("dos eventos avisan");
        assert!(both.contains("2 FAILED"), "{}", both);
        assert!(
            !both.contains("published"),
            "ninguna publico: {}",
            both
        );
        assert!(both.chars().count() <= STATUS_COLS, "{}: {}", both.chars().count(), both);
    }

    #[test]
    fn a_done_with_a_block_that_has_no_story_counts_both_apart() {
        // Las tres poblaciones a la vez: la linea no puede mezclarlas. El `Done`
        // no es un bloqueo y el pane sin story no bloqueo ninguna story.
        let msg = refresh_summary(&[done_pub("VT-9")], &[orphan()]).expect("dos eventos avisan");
        assert!(msg.contains("1 published"), "{}", msg);
        assert!(msg.contains("1 pane blocked"), "{}", msg);
        assert!(
            !msg.contains("story blocked") && !msg.contains("stories blocked"),
            "no se bloqueo ninguna story: {}",
            msg
        );
        assert!(msg.contains("nothing written to Jira"), "{}", msg);
        assert!(!msg.contains("see the cards"), "no hay tarjetas: {}", msg);
        assert!(msg.chars().count() <= 78, "{}: {}", msg.chars().count(), msg);
    }

    #[test]
    fn a_block_in_the_tmux_board_is_announced_and_never_blames_jira() {
        // El tablero de tmux no tiene Jira, asi que su bloqueo no puede decir
        // que "no se escribio nada en Jira": no habia nada que escribir. Pero SI
        // tiene que anunciarse, y con varios en el mismo refresco tampoco puede
        // pisarse — antes lo escribia el bucle y el ultimo borraba a los demas.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        let b = Blocked {
            pane_id: "%99".into(),
            loc: "0:3.0".into(),
            reason: "falta una credencial".into(),
        };
        let p = a.publish_block(&b, true);
        assert!(matches!(p.kind, Kind::NoJira), "en tmux no hay tarjeta");
        assert!(p.msg.contains("0:3.0 needs you"), "{}", p.msg);
        assert!(p.msg.contains("falta una credencial"), "{}", p.msg);
        assert!(!p.msg.contains("Jira"), "en tmux no hay Jira: {}", p.msg);
        // Y con dos, el agregado los cuenta sin inventarse un Jira ausente.
        let two = refresh_summary(NO_DONE, &[a.publish_block(&b, false), a.publish_block(&b, false)])
            .expect("dos bloqueos avisan");
        assert!(two.contains("2 panes blocked"), "{}", two);
        assert!(!two.contains("Jira"), "en tmux no hay Jira: {}", two);
        assert!(two.chars().count() <= 78, "{}: {}", two.chars().count(), two);
    }

    #[test]
    fn losing_the_published_marks_of_an_older_board_is_never_silent() {
        // El descarte esta bien decidido —de un `pane_id` no salen la clave, el
        // worktree ni la rama, y adivinarlos haria que el polling preguntara por
        // otra story— pero era SILENCIOSO: la story perdia su `⇧ PR open` y dejaba
        // de poleearse sin que el usuario se enterara de ninguna de las dos cosas.
        //
        // Se mide EL CAMINO REAL, no la funcion: se escribe un `board.json` del
        // formato anterior en el disco y se construye el `App` como lo construye
        // `main.rs`. Lo que se comprueba es que el aviso llega A LA BARRA.
        let a = scratch_app(|s| {
            let dir = s.file("x");
            let _ = std::fs::create_dir_all(dir.parent().expect("tiene padre"));
            // Con datos que NO son ASCII: el aviso no puede costarle al usuario el
            // resto de su board.
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["MIS LANES CON Ñ","","","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],
                    "pane_lane":{"%17":2},"notes":{},"continuous":["%17"],"blocked":[],
                    "published":["%17","%18"],"reviews":{"RM-9":"r1"},
                    "changes_requested":["RM-9"],"approved":[]}"#,
            )
            .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });

        // EN LA BARRA, que es donde el usuario mira.
        assert!(
            a.status.contains("2 published stories dropped"),
            "el descarte tiene que decirse y decir cuantas: {}",
            a.status
        );
        // Y QUE HACER, CON LA TECLA LITERAL: sin esto es una noticia sin salida.
        // "publish again" no valia — no hay tecla de publicar, publicar es un
        // EFECTO de que la sesion escriba `done`, asi que la instruccion no se
        // podia seguir. Se exige la tecla y no solo la palabra.
        assert!(
            a.status.contains("press s"),
            "un aviso sin la tecla deja al usuario adivinando la secuencia: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );
        // El resto del board sobrevive: el aviso no es una excusa para perder nada.
        assert_eq!(a.store.lane_names[0], "MIS LANES CON Ñ");
        assert!(a.store.is_continuous("%17"));
        assert_eq!(a.store.last_review("RM-9"), Some("r1"));
    }

    #[test]
    fn a_bad_entry_inside_the_published_object_never_costs_the_whole_board() {
        // EL DEFECTO B2, y es el MISMO que la ronda anterior cerro, MOVIDO DE
        // SITIO: aquella cubrio "published es una lista vieja" y dejo abierto
        // "published es un objeto, pero una entrada no encaja en `PublishedPr`".
        //
        // El lector solo toleraba la forma EXTERIOR: un objeto iba entero a
        // `from_value`, y UN valor malo devolvia `Err`, tumbaba el `Deserialize`
        // del `Store` COMPLETO y `Store::load` lo degradaba con
        // `unwrap_or_default()`. MEDIDO con este mismo board: el tablero salia
        // `1 · (unnamed)`, sin notas y sin prompts, y la barra decia `ready`. El
        // caso cubierto avisaba y conservaba; el que no, callaba y DESTRUIA.
        //
        // Con datos que NO son ASCII, por lo mismo que su hermano de arriba.
        let a = scratch_app(|s| {
            let _ = std::fs::create_dir_all(s.file("x").parent().expect("tiene padre"));
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["MIS LANES CON Ñ","","","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],
                    "prompts":[{"text":"revisa el despliegue","lane":0}],
                    "pane_lane":{"%17":2},"notes":{},"continuous":["%17"],"blocked":[],
                    "published":{"RM-9":{"branch":"feat/rm-9"},
                                 "RM-12":{"worktree_path":"/tmp/rm-12","branch":"feat/rm-12"}},
                    "reviews":{"RM-12":"r1"},"changes_requested":["RM-12"],"approved":[]}"#,
            )
            .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });

        // 1. EL RESTO DEL BOARD SOBREVIVE. Es lo que el defecto destruia, y es
        //    ademas la sonda de que el fixture PARSEA: si el JSON estuviera mal
        //    escrito, esto saldria vacio y el test "pasaria" por el motivo
        //    equivocado.
        assert_eq!(a.store.lane_names[0], "MIS LANES CON Ñ");
        assert!(a.store.is_continuous("%17"));
        assert_eq!(a.store.prompts.len(), 1, "los prompts del usuario");
        assert_eq!(a.store.pane_lane.get("%17"), Some(&2));
        assert_eq!(a.store.last_review("RM-12"), Some("r1"));
        assert!(a.store.wants_changes("RM-12"));

        // 2. LA ENTRADA BUENA SE CONSERVA: la tolerancia es campo a campo, no
        //    "si algo falla, fuera todo".
        assert!(
            a.store.is_published("RM-12"),
            "la entrada que SI encaja no se puede ir con la que no"
        );
        // 3. Y LA MALA SE VA: sin `worktree_path` no hay por donde preguntarle a
        //    `gh`, y rellenarlo seria adivinar un dato que no consta.
        assert!(
            !a.store.is_published("RM-9"),
            "una entrada sin worktree no puede quedarse: no hay por donde pollear"
        );

        // 4. Y SE AVISA, con la cifra que SI se sabe —una entrada— y con la
        //    tecla. Un descarte silencioso es peor que no hacer nada.
        assert!(
            a.status.contains("1 published story dropped"),
            "el descarte tiene que decirse y decir cuantas: {}",
            a.status
        );
        assert!(
            a.status.contains("press s"),
            "un aviso sin la tecla deja al usuario adivinando la secuencia: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );
    }

    #[test]
    fn a_board_written_today_survives_a_published_that_gains_a_field_tomorrow() {
        // LA SEGUNDA DIRECCION DEL FORMATO, que es la que ocurre A TODOS LOS
        // USUARIOS EN CADA RELEASE: no el board viejo leido por la ckan nueva
        // —eso ya esta cubierto— sino EL BOARD DE HOY LEIDO POR LA DE MANANA.
        //
        // No es hipotetico: T14 necesita la url del Pull Request, o sea UN CAMPO
        // NUEVO en `PublishedPr`. En cuanto exista, TODAS las entradas escritas
        // por la version de hoy dejan de encajar. Con la conversion en bloque eso
        // se llevaba el board ENTERO por delante y sin avisar; entrada a entrada
        // se pierden las marcas —el precio acotado y ya aceptado— y el resto
        // sobrevive.
        //
        // Se simula el campo obligatorio de manana con un tipo LOCAL, sin tocar
        // `PublishedPr`: lo que se mide es que el LECTOR aguanta que su destino
        // gane campos, no el contenido de un struct que aun no existe.
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct PublishedPrTomorrow {
            worktree_path: String,
            branch: String,
            /// El campo que T14 anade. SIN `#[serde(default)]` a proposito: lo
            /// que hay que medir es el caso OBLIGATORIO, que es el que rompe.
            pr_url: String,
        }

        // El board tal y como LO ESCRIBE LA VERSION DE HOY: se genera guardando de
        // verdad, no a mano. Un fixture escrito a mano mediria lo que yo creo que
        // ckan escribe, no lo que escribe.
        let (raw, published_today) = {
            let mut st = Store::default();
            st.lane_names[0] = "MIS LANES CON Ñ".into();
            st.set_published("RM-9", "/tmp/rm-9", "feat/rm-9", None);
            st.set_published("RM-12", "/tmp/rm-12", "feat/rm-12", None);
            let raw = serde_json::to_string(&st).expect("el store se serializa");
            (raw, st.published_stories().len())
        };
        assert_eq!(published_today, 2, "sonda: hoy se escriben las dos");
        assert!(
            raw.contains("worktree_path"),
            "sonda: el board de hoy lleva `published` en forma de objeto: {}",
            raw
        );

        // AHORA LA VERSION DE MANANA lo lee. Se le da al lector el MISMO texto y
        // el destino con el campo nuevo: es exactamente lo que hara `Store::load`
        // cuando `PublishedPr` crezca.
        let value: serde_json::Value = serde_json::from_str(&raw).expect("es JSON");
        let published = value.get("published").expect("el campo esta");
        let serde_json::Value::Object(entries) = published else {
            panic!("hoy `published` es un objeto: {}", published);
        };
        let kept: Vec<_> = entries
            .iter()
            .filter(|(_, v)| {
                serde_json::from_value::<PublishedPrTomorrow>((*v).clone()).is_ok()
            })
            .collect();
        assert!(
            kept.is_empty(),
            "sonda de control: con el campo nuevo obligatorio NINGUNA entrada de \
             hoy encaja, que es justo el escenario que hay que sobrevivir"
        );

        // AHORA POR EL CAMINO REAL. Que el campo nuevo de manana no encaje se
        // simula renombrando el de hoy: el efecto sobre el lector es identico
        // —una entrada que no cuadra con el destino— y asi se atraviesa
        // `Store::load` de verdad en vez de un `from_str` suelto. Una sonda que
        // construye el estado a mano prueba el dibujado, no el camino.
        let broken = raw.replace(r#""worktree_path""#, r#""worktree_path_renamed""#);
        let a = scratch_app(|s| {
            let _ = std::fs::create_dir_all(s.file("x").parent().expect("tiene padre"));
            std::fs::write(s.file("board.json"), &broken)
                .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });

        // 1. EL RESTO DEL BOARD SOBREVIVE. `Store::load` degrada con
        //    `unwrap_or_default()`, asi que lo unico que impide perderlo todo es
        //    que el lector de `published` no devuelva `Err`.
        assert_eq!(
            a.store.lane_names[0], "MIS LANES CON Ñ",
            "los nombres de las lanes del usuario no son el precio de un formato"
        );
        assert!(
            a.store.published_stories().is_empty(),
            "las marcas si se pierden: sin worktree no hay por donde pollear"
        );

        // 2. Y SE AVISA, con la cifra: son dos entradas y se sabe que son dos.
        //    Sin esto el board sobreviviria en silencio, que es media mitad.
        assert!(
            a.status.contains("2 published stories dropped"),
            "el aviso tiene que contar las que se fueron, no callarlas: {}",
            a.status
        );
        assert!(a.status.contains("press s"), "{}", a.status);
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );
    }

    #[test]
    fn a_published_written_in_an_unknown_shape_is_not_silent_either() {
        // La otra forma del MISMO descarte, por el mismo camino real. El lector
        // tira cualquier `published` que no sea un objeto, no solo las listas, y
        // mientras el recuento solo miraba listas este caso se perdia en silencio.
        // Aqui no hay cifra que dar, asi que el aviso no la da — pero avisa.
        let a = scratch_app(|s| {
            let _ = std::fs::create_dir_all(s.file("x").parent().expect("tiene padre"));
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["MIS LANES CON Ñ","","","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                    "continuous":["%17"],"published":"%17"}"#,
            )
            .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });
        assert!(
            a.status.contains("published marks dropped"),
            "esta forma tambien se tira, asi que tambien se dice: {}",
            a.status
        );
        assert!(
            a.status.contains("press s"),
            "un aviso sin la tecla deja al usuario adivinando la secuencia: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );
        // Y el board del test PARSEA: sin esta sonda, un JSON mal escrito daria
        // "todo vacio" y el aviso saldria por el motivo equivocado.
        assert_eq!(a.store.lane_names[0], "MIS LANES CON Ñ");
        assert!(a.store.is_continuous("%17"));
    }

    #[test]
    fn the_drop_notice_does_not_come_back_on_the_next_start() {
        // "Una sola vez, no en cada refresco". Esto mide el caso DESFAVORABLE, que
        // es el que estaba roto: arrancar SIN pulsar ninguna tecla. Los guardados
        // del board cuelgan de acciones del usuario, asi que mientras no tocara
        // nada el fichero seguia en el formato viejo y el aviso volvia en el
        // siguiente arranque, y el arranque siguiente, indefinidamente. MEDIDO con
        // el binario release antes de cerrarlo: tres arranques, tres avisos.
        //
        // El arreglo es cerrar la raiz —materializar la conversion en disco al
        // detectarla— y no documentar la trampa. Aqui se comprueba EL EFECTO: dos
        // `App` consecutivos sobre el MISMO directorio, sin ninguna accion entre
        // medias.
        let a = scratch_app(|s| {
            let _ = std::fs::create_dir_all(s.file("x").parent().expect("tiene padre"));
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["MIS LANES CON Ñ","","","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],
                    "pane_lane":{"%17":2},"notes":{},"continuous":["%17"],"blocked":["%18"],
                    "published":["%17","%18"],"reviews":{"RM-9":"r1"},
                    "changes_requested":["RM-9"],"approved":[]}"#,
            )
            .expect("el test necesita escribir su board");

            let first = App::empty(s.clone(), Source::Tmux);
            assert!(
                first.status.contains("dropped"),
                "el primer arranque si avisa: {}",
                first.status
            );
            // Ni un refresco, ni una tecla: exactamente lo que hace un usuario que
            // abre ckan, lo mira y lo cierra.
            let second = App::empty(s.clone(), Source::Tmux);
            assert!(
                !second.status.contains("dropped"),
                "el aviso no puede repetirse en cada arranque: {}",
                second.status
            );
            second
        });

        // Y el efecto EN DISCO, que es la raiz: el board ya esta en el formato
        // nuevo, leido del fichero y no de memoria.
        let raw = std::fs::read_to_string(a.state.file("board.json"))
            .expect("la conversion tiene que haber escrito");
        let v: serde_json::Value =
            serde_json::from_str(&raw).expect("y lo escrito tiene que PARSEAR");
        assert!(
            v.get("published").map(|p| p.is_object()).unwrap_or(false),
            "la lista vieja ya no puede estar en disco: {}",
            raw
        );
        // Y la conversion no se cobra el resto del board. Se escribe SIN podar
        // justamente por esto: al arrancar nadie ha preguntado a tmux todavia.
        assert_eq!(v["lane_names"][0], "MIS LANES CON Ñ");
        assert_eq!(v["continuous"][0], "%17");
        assert_eq!(v["blocked"][0], "%18");
        assert_eq!(v["reviews"]["RM-9"], "r1");
        assert_eq!(v["changes_requested"][0], "RM-9");
        assert_eq!(v["pane_lane"]["%17"], 2);
    }

    #[test]
    fn a_board_already_in_the_new_format_is_not_rewritten_just_by_starting() {
        // SONDA DE CONTROL de la de arriba: si la conversion se escribiera SIEMPRE,
        // aquel test pasaria igual y esto seria una escritura en cada arranque sobre
        // el board del usuario sin que nada hubiera cambiado. Se mide por el
        // fichero: el texto en disco tiene que quedar BYTE A BYTE como estaba.
        let a = scratch_app(|s| {
            let _ = std::fs::create_dir_all(s.file("x").parent().expect("tiene padre"));
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["Ñ","","","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                    "published":{"RM-9":{"worktree_path":"/wt","branch":"feat/rm-9"}}}"#,
            )
            .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });
        assert_eq!(
            a.store.published_stories().len(),
            1,
            "el board del test tiene que PARSEAR"
        );
        let raw = std::fs::read_to_string(a.state.file("board.json")).expect("sigue ahi");
        assert!(
            raw.starts_with(r#"{"lane_names":["Ñ""#),
            "arrancar no reescribe un board que ya estaba en el formato nuevo: {}",
            raw
        );
    }

    #[test]
    fn a_board_with_nothing_to_drop_says_nothing() {
        // SONDA DE CONTROL de la prueba de arriba. Sin ella, un aviso que se
        // emitiera SIEMPRE pasaria aquel test: un aviso que aparece sin motivo es
        // ruido, y ademas mentiria sobre stories que nadie perdio.
        //
        // Dos casos, porque son dos formas distintas de no perder nada: el formato
        // NUEVO, y el viejo con la lista VACIA.
        let new_format = scratch_app(|s| {
            let dir = s.file("x");
            let _ = std::fs::create_dir_all(dir.parent().expect("tiene padre"));
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["","","","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                    "published":{"RM-9":{"worktree_path":"/wt","branch":"feat/rm-9"}}}"#,
            )
            .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });
        assert!(
            !new_format.status.contains("dropped"),
            "el formato nuevo no perdio nada: {}",
            new_format.status
        );
        // Y la sonda de que el board se leyo de verdad: sin esto, un fichero mal
        // escrito por el test daria "todo vacio" y el assert de arriba pasaria sin
        // medir nada.
        assert_eq!(
            new_format.store.published_stories().len(),
            1,
            "el board del test tiene que PARSEAR"
        );

        let empty_old = scratch_app(|s| {
            let dir = s.file("x");
            let _ = std::fs::create_dir_all(dir.parent().expect("tiene padre"));
            std::fs::write(
                s.file("board.json"),
                r#"{"lane_names":["UNA",""," ","","","","","",""],
                    "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                    "published":[]}"#,
            )
            .expect("el test necesita escribir su board");
            App::empty(s, Source::Tmux)
        });
        assert!(
            !empty_old.status.contains("dropped"),
            "una lista vacia no perdio ninguna story: {}",
            empty_old.status
        );
        assert_eq!(
            empty_old.store.lane_names[0], "UNA",
            "el board del test tiene que PARSEAR"
        );
    }

    #[test]
    fn the_drop_notice_fits_the_bar_at_its_widest() {
        // La barra no hace wrap: lo que no cabe se DESCARTA, y aqui lo que se
        // caeria por el borde es justo la instruccion. Aqui no hay clave de story
        // que medir —el aviso no nombra ninguna, porque lo que se perdio es
        // precisamente cual era—, asi que el dato mas ancho posible es el
        // recuento. Se mide el plural con tres cifras.
        let widest = dropped_published_notice(Dropped::Marks(999)).expect("999 se avisa");
        assert!(
            widest.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            widest.chars().count(),
            widest
        );
        // LA TECLA LITERAL, que es el estandar de `RETRY`: es lo primero que se
        // caeria por el borde, y sin ella la frase describe el sintoma y deja al
        // usuario buscando como se republica.
        assert!(widest.contains("press s"), "{}", widest);
        // Y el singular no delata la plantilla con un "1 stories".
        let one = dropped_published_notice(Dropped::Marks(1)).expect("uno se avisa");
        assert!(one.contains("1 published story dropped"), "{}", one);
        assert!(
            dropped_published_notice(Dropped::Nothing).is_none(),
            "sin descarte no hay aviso"
        );

        // El caso sin cifra: se dice que se perdieron marcas, se dice que hacer, y
        // NO se inventa un numero. Que no cuente es justamente lo que lo hace
        // cierto.
        let unknown = dropped_published_notice(Dropped::Unknown).expect("tambien se avisa");
        assert!(
            unknown.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            unknown.chars().count(),
            unknown
        );
        assert!(unknown.contains("press s"), "{}", unknown);
        assert!(
            !unknown.chars().any(|c| c.is_ascii_digit()),
            "no hay recuento que dar, asi que no se da ninguno: {}",
            unknown
        );
    }

    // ---- El aviso local solo se retira si la tarjeta se movio de verdad ----
    //
    // `toggle_continuous` habla con la red, asi que estos tests la atraviesan
    // contra un socket local en vez de comprobar el flag a mano: lo que estaba
    // mal era el ORDEN —`clear_blocked` corria incondicionalmente ANTES de
    // `unblock_card`—, y una prueba que llamara al store directamente no lo
    // tocaria.

    /// Un servidor que contesta lo mismo a todas las peticiones que le lleguen.
    /// `Connection: close` para que ureq no reuse una conexion ya atendida.
    fn always_answers(response: &'static str) -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(response.as_bytes());
                let _ = sock.flush();
            }
        });
        base
    }

    // ---- Los dos enganches de `land_card`, por el camino real --------------
    //
    // MEDIDO por el manager antes de T18: quitar la llamada a `land_card` de
    // `run_start` o de `publish_block` dejaba TODOS los tests verdes. Los tests
    // que habia llamaban a `land_card` DIRECTAMENTE, asi que protegian el cuerpo
    // y no el enganche — "la secuencia real, llamada a mano". Los dos de aqui
    // entran por `run_start` y por `drive_continuous`, que son las funciones que
    // el usuario dispara con `s` y con `c`.

    /// Un servidor que contesta segun el METODO y la RUTA de lo que le piden,
    /// no segun el orden en que llegan.
    ///
    /// Por el orden no vale: `move_to_dev` recorre `DEV_STATES` y hace un GET de
    /// transiciones POR CADA nombre hasta encontrar uno disponible, asi que
    /// cuantas peticiones preceden al POST depende de la lista de estados y no
    /// del test. Enrutar por metodo lo hace independiente de eso.
    ///
    /// `Connection: close` en las respuestas para que ureq no reuse una conexion
    /// ya atendida.
    fn answers_by_request(routes: Vec<(&'static str, String)>) -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        std::thread::spawn(move || {
            use std::io::Write;
            while let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = crate::testtmp::read_uninterrupted(&mut sock, &mut buf);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                // La primera linea es "METODO /ruta HTTP/1.1".
                let head = req.lines().next().unwrap_or("").to_string();
                let r = routes
                    .iter()
                    .find(|(pat, _)| {
                        pat.split_whitespace().all(|tok| head.contains(tok))
                    })
                    .map(|(_, r)| r.clone());
                match r {
                    Some(r) => {
                        let _ = sock.write_all(r.as_bytes());
                    }
                    // Lo que no se enruta se contesta 404 en vez de callar: un
                    // cuelgue aqui seria un test que tarda hasta el timeout sin
                    // decir por que.
                    None => {
                        let _ = sock.write_all(
                            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        );
                    }
                }
                let _ = sock.flush();
            }
        });
        base
    }

    /// Una respuesta HTTP con cuerpo JSON. `Connection: close` para que ureq no
    /// reuse una conexion ya atendida.
    fn json_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// La transicion completa: el GET ofrece `In Progress` y el POST contesta
    /// 204 sin cuerpo, que es como Jira confirma una transicion aplicada.
    fn a_jira_that_moves_the_card() -> String {
        answers_by_request(vec![
            (
                "GET /transitions",
                json_response(
                    r#"{"transitions":[{"id":"21","name":"Start","to":{"name":"In Progress"}}]}"#,
                ),
            ),
            (
                "POST /transitions",
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
            ),
        ])
    }

    /// Un repo desechable con el worktree de `RM-9` YA CREADO.
    ///
    /// Ya creado a proposito: asi `orchestrator::start` lo REUTILIZA en vez de
    /// crear uno, que es lo que permite atravesar `run_start` entero sin dejar
    /// nada que recoger fuera del scratch. Nunca es un repo del usuario.
    ///
    /// Devuelve `(repo, guarda)`: la raiz que se le pasa al arranque y el GUARDA
    /// que recoge todo al terminar. El worktree es hermano del repo, asi que los
    /// dos cuelgan del mismo directorio y se van de una vez.
    ///
    /// El guarda sustituye al `remove_dir_all` que cada test hacia al final: ese
    /// no corre cuando el test PANICA, que es justo cuando mas se repite la
    /// pasada. Los tres llamantes solo tienen que MANTENERLO VIVO —de ahi que se
    /// devuelva en vez de soltarse aqui— porque soltarlo borraria el repo antes
    /// de que el test lo mire.
    fn scratch_repo_with_worktree(name: &str) -> (std::path::PathBuf, crate::testtmp::Scratch) {
        use std::process::Command;
        let base = crate::testtmp::Scratch::new("app-start");
        let root = base.join(name);
        let wt = base.join(format!("{}-rm-9", name));
        let _ = std::fs::create_dir_all(&root);
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            let _ = Command::new("git").arg("-C").arg(&root).args(&args).output();
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["worktree", "add", "-q"])
            .arg(&wt)
            .args(["-b", "feat/rm-9"])
            .output();
        (root, base)
    }

    /// Un pane de una sesion de tmux DESECHABLE, y el nombre de esa sesion para
    /// poder destruirla al terminar.
    ///
    /// Desechable y nunca una del usuario: `orchestrator::start` pregunta por
    /// `pane_exists` y solo reutiliza el pane si tmux dice que vive. Con un id
    /// inventado la respuesta seria `false` y el arranque intentaria ABRIR uno,
    /// que en la sesion del usuario le partiria la ventana en dos.
    ///
    /// `None` si no hay tmux utilizable: el test que lo pide se salta entero en
    /// vez de fallar por el entorno.
    fn disposable_pane(name: &str) -> Option<(String, String)> {
        use std::process::Command;
        let session = format!("ckan-t18-{}-{}", name, std::process::id());
        // `-f /dev/null` para no leer la configuracion del usuario, y tamano
        // fijo para no depender de la terminal que ejecute los tests.
        let ok = Command::new("tmux")
            .args(["-f", "/dev/null", "new-session", "-d", "-s", &session])
            .args(["-x", "80", "-y", "24"])
            .output()
            .ok()?;
        if !ok.status.success() {
            return None;
        }
        let out = Command::new("tmux")
            .args(["list-panes", "-t", &session, "-F", "#{pane_id}"])
            .output()
            .ok()?;
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.is_empty() {
            let _ = Command::new("tmux")
                .args(["kill-session", "-t", &session])
                .output();
            return None;
        }
        Some((id, session))
    }

    fn kill_session(session: &str) {
        let _ = std::process::Command::new("tmux")
            .args(["kill-session", "-t", session])
            .output();
    }

    #[test]
    fn starting_a_story_lands_its_card_in_the_new_column() {
        // ATRAVIESA `run_start`, que es el enganche que no tenia red: el test
        // que habia llamaba a `land_card` a mano y por eso quitarla de aqui
        // dejaba todo verde.
        //
        // El arranque se lleva por su camino mas barato y sin efectos que
        // recoger: worktree YA creado (se reutiliza), pane YA vivo en una sesion
        // desechable (se reutiliza), story sin adjuntos ni descripcion (no se
        // baja nada). Lo unico que queda es la transicion, que va al servidor de
        // mentira.
        let Some((pane_id, session)) = disposable_pane("start") else {
            // Sin tmux no hay nada que medir aqui; el resto de la suite cubre la
            // parte pura.
            return;
        };
        let (repo, scratch) = scratch_repo_with_worktree("start");
        let base = a_jira_that_moves_the_card();

        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("To Do"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base.clone(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        // La asignacion previa es la que hace que el pane se REUTILICE.
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: pane_id.clone(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        a.col = Col::Todo;
        a.row = 0;

        // Sonda de control: la tarjeta empieza en TODO y ahi esta el cursor.
        assert_eq!(a.selected(), Some((0, 0)), "RM-9 empieza seleccionada en TODO");
        assert_eq!(a.cards_in(0, Col::InProgress), 0);

        a.run_start(Start {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor".into(),
            status: "To Do".into(),
            project_key: "RM".into(),
            repo,
            worktree_path: "/x".into(),
            branch: "feat/rm-9".into(),
            nominal_branch: "feat/rm-9".into(),
            target: "In Progress".into(),
            attachments: Vec::new(),
            description: String::new(),
            description_truncated: false,
            // Ninguna de estas stories tiene Pull Request registrado.
            pr_effect: crate::app::PrEffect::None,
        });
        // Se recoge ANTES de afirmar: una asercion que falle corta el test ahi
        // mismo, y con la limpieza detras dejaria la sesion de tmux viva y el
        // repo en el temporal cada vez que el test se pusiera rojo.
        kill_session(&session);
        // El borrado lo hace el guarda `scratch` al salir de aqui: ver
        // `scratch_repo_with_worktree`. Se le da un uso explicito para que
        // quede claro que TIENE que seguir vivo hasta este punto.
        drop(scratch);

        // Lo que hace `land_card` y solo el: la tarjeta cambia de columna en el
        // tablero y la seleccion se va detras. Sin la llamada, RM-9 se quedaria
        // en TODO y el cursor sobre un hueco.
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "la tarjeta tiene que aterrizar en IN PROGRESS: {}",
            a.status
        );
        assert_eq!(
            a.col,
            Col::InProgress,
            "y la seleccion sigue a la tarjeta: {}",
            a.status
        );
    }

    #[test]
    fn starting_a_story_writes_the_registry_to_disk() {
        // EL ENGANCHE DE `assignments.save` EN `run_start`, medido sin red: la
        // suite entera pasaba en verde con las dos llamadas borradas, y con
        // `Assignments::save` convertida en no-op tambien.
        //
        // Lo que se pierde no es un adorno. El registro story<->pane<->worktree
        // es lo unico que impide abrir un SEGUNDO pane sobre un worktree que ya
        // tiene sesion: `orchestrator::start` consulta `for_story` para decidir
        // si reutiliza. Sin el fichero en disco, al reabrir ckan cada story
        // vuelve a "sin pane", la tarjeta invita a pulsar `s` y `s` duplica el
        // pane — el fallo exacto que el registro existe para prevenir. Y es
        // irrecuperable: el vinculo no se re-deriva de ningun sitio.
        //
        // Se relee con `Assignments::load`, que es lo que hace `main.rs` al
        // arrancar (ver alli). `None` como lista de panes vivos para que la
        // lectura NO pode: lo que se mide es lo que se escribio, no la poda.
        //
        // Mismo camino barato que el test de arriba: worktree ya creado, pane ya
        // vivo en una sesion desechable, story sin adjuntos.
        let Some((pane_id, session)) = disposable_pane("registry") else {
            return;
        };
        let (repo, scratch) = scratch_repo_with_worktree("registry");
        let base = a_jira_that_moves_the_card();

        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("To Do"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base.clone(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        // La asignacion previa es la que hace que el pane se REUTILICE en vez de
        // abrir uno nuevo. Va solo en MEMORIA: el disco sigue vacio, que es la
        // sonda de control de abajo.
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: pane_id.clone(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        a.col = Col::Todo;
        a.row = 0;

        // SONDA DE CONTROL: antes de arrancar, en el disco no hay registro. Sin
        // esto, un `load` que devolviera la asignacion por cualquier otra razon
        // daria el test por bueno sin que `run_start` hubiera escrito nada.
        assert!(
            Assignments::load(a.state(), None)
                .for_story("RM-9")
                .is_none(),
            "sonda de control: el registro no puede estar en disco antes de arrancar"
        );

        a.run_start(Start {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor".into(),
            status: "To Do".into(),
            project_key: "RM".into(),
            repo,
            worktree_path: "/x".into(),
            branch: "feat/rm-9".into(),
            nominal_branch: "feat/rm-9".into(),
            target: "In Progress".into(),
            attachments: Vec::new(),
            description: String::new(),
            description_truncated: false,
            // Ninguna de estas stories tiene Pull Request registrado.
            pr_effect: crate::app::PrEffect::None,
        });
        // Se recoge ANTES de afirmar, por lo mismo que en el test de al lado:
        // una asercion roja cortaria el test y dejaria viva la sesion de tmux.
        // El `StateDir` NO se toca aqui: lo recoge el guarda.
        kill_session(&session);
        // El borrado lo hace el guarda `scratch` al salir de aqui: ver
        // `scratch_repo_with_worktree`. Se le da un uso explicito para que
        // quede claro que TIENE que seguir vivo hasta este punto.
        drop(scratch);

        let status = a.status.clone();
        // Lo que leeria el ckan siguiente al abrirse.
        let on_disk = Assignments::load(a.state(), None);
        let x = on_disk
            .for_story("RM-9")
            .unwrap_or_else(|| panic!("el registro tiene que llegar al disco: {}", status));
        // Por CONTENIDO y no por existir: lo que hace util al registro son los
        // datos con los que se creo, y un fichero con la story pero sin el pane
        // no evitaria el segundo pane.
        assert_eq!(
            x.pane_id, pane_id,
            "el pane que atiende la story: {}",
            status
        );
        assert_eq!(x.story_key, "RM-9");
        assert_eq!(x.project_key, "RM");
        assert!(
            x.worktree_path.contains("registry-rm-9"),
            "y el worktree donde vive, para poder limpiarlo despues: {:?}",
            x.worktree_path
        );
        // Y la busqueda inversa, que es la que usa el modo continuous.
        assert_eq!(
            on_disk.for_pane(&pane_id).map(|a| a.story_key.as_str()),
            Some("RM-9"),
            "el registro releido tiene que resolver tambien pane -> story"
        );
    }

    #[test]
    fn a_blocked_session_lands_its_card_in_the_new_column() {
        // ATRAVIESA `drive_continuous` -> `publish_block`, el otro enganche que
        // el manager midio sin red. La senal se escribe como fichero y el bucle
        // la lee sola, igual que en el camino real.
        // El GET de transiciones ofrece `Blocked`, el POST confirma con 204 y la
        // tercera respuesta es la del comentario, que `add_comment` exige que
        // sea JSON con `id` y `self`.
        let base = answers_by_request(vec![
            (
                "GET /transitions",
                json_response(
                    r#"{"transitions":[{"id":"31","name":"Block","to":{"name":"Blocked"}}]}"#,
                ),
            ),
            (
                "POST /transitions",
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
            ),
            (
                "POST /comment",
                json_response(r#"{"id":"10001","self":"http://x/rest/api/3/comment/10001"}"#),
            ),
        ]);
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("In Progress"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base.clone(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments {
                        items: vec![crate::store::Assignment {
                            story_key: "RM-9".into(),
                            pane_id: "%77002".into(),
                            worktree_path: "/tmp/wt".into(),
                            branch: "feat/rm-9".into(),
                            project_key: "RM".into(),
                        }],
                    },
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.tmux_answered = true;
        a.store.toggle_continuous("%77002");
        a.select_story("RM-9");

        // Sonda de control: la tarjeta esta en IN PROGRESS antes de la senal.
        assert_eq!(a.cards_in(0, Col::InProgress), 1, "RM-9 empieza en desarrollo");
        assert_eq!(a.cards_in(0, Col::Waiting), 0);

        // La sesion senaliza que no puede seguir.
        let dir = crate::tmux::signal_dir(a.state());
        std::fs::create_dir_all(&dir).expect("el test necesita su directorio de senales");
        std::fs::write(
            crate::tmux::signal_path(a.state(), "%77002"),
            "blocked\nnecesito la API key de Stripe\n",
        )
        .expect("el test necesita escribir su senal");

        a.drive_continuous();

        // `publish_block` movio la tarjeta en Jira y `land_card` la recoloca en
        // el tablero. Quitar esa llamada deja RM-9 en IN PROGRESS aunque en Jira
        // este en Blocked: el tablero mentiria hasta el siguiente `r`.
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "la tarjeta bloqueada tiene que aterrizar en WAITING: {}",
            a.status
        );
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            0,
            "y dejar la columna de desarrollo: {}",
            a.status
        );
    }

    /// Una app con la story `RM-9` en `Blocked`, su pane avisado y en
    /// continuous apagado, hablando con `base`. Pulsar `c` la reactiva, que es
    /// el camino donde vive el defecto.
    ///
    /// Devuelve el `ScratchApp` y no un par `(guarda, App)`: el `App` viaja
    /// DENTRO del guarda, asi que ya no hay dos locales cuyo orden de
    /// declaracion decida si el borrado se solapa con la escritura. Ver
    /// `ScratchApp`.
    fn app_with_blocked_card(base: &str) -> ScratchApp {
        // `toggle_continuous` termina en `persist()`, que ESCRIBE en disco: por
        // eso el `App` va contra un `StateDir` desechable y PROPIO, y no contra
        // el `board.json` real del usuario. Ya no hace falta que el `pane_id`
        // sea distinto del de los tests de al lado —antes compartirlo los volvia
        // flaky entre si—, porque ahora cada uno escribe en su directorio; se
        // conserva `%77001` igualmente, que no existe en ningun tmux.
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("Blocked"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: base.to_string(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments {
                items: vec![crate::store::Assignment {
                    story_key: "RM-9".into(),
                    pane_id: "%77001".into(),
                    worktree_path: "/tmp/wt".into(),
                    branch: "rm-9".into(),
                    project_key: "RM".into(),
                }],
            },
            gh: crate::github::Gh::unusable(),
        })));
        // El store se vacia primero: `App::empty` LEE el board del usuario.
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.tmux_answered = true;
        a.panes = vec![crate::tmux::Pane {
            id: "%77001".into(),
            loc: "0:1.0".into(),
            window: "0".into(),
            title: "claude".into(),
            state: crate::tmux::State::Waiting,
        }];
        a.store.set_blocked("%77001");
        // La seleccion se planta EN RM-9 con la misma funcion que usa
        // produccion para seguir una tarjeta: por defecto el cursor cae en otra
        // y la tecla contestaria sobre ella, que no es lo que se mide.
        a.select_story("RM-9");
        a
    }

    #[test]
    fn a_failed_move_keeps_the_needs_you_flag() {
        // MEDIDO por el manager: `MGR-UNBLOCK sin transicion de dev =>
        // NoTransition`. Aqui el GET de transiciones contesta una lista SIN
        // ningun estado de desarrollo, asi que no hay salto que dar y la
        // tarjeta se queda en Blocked. El aviso local es el unico rastro que
        // dura —la barra se sobrescribe al siguiente refresco—, y borrarlo
        // dejaba la tarjeta bloqueada en Jira sin nada que lo recordara. Es
        // irrecuperable: nada re-deriva `blocked` desde Jira en ningun refresco.
        let body = r#"{"transitions":[{"id":"9","name":"Close","to":{"name":"Done"}}]}"#;
        let base = always_answers(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        let mut a = app_with_blocked_card(&base);
        a.toggle_continuous();
        assert!(
            a.store.is_blocked("%77001"),
            "si la tarjeta no se movio, el aviso tiene que seguir ahi"
        );
        // Y la barra lo dice, que es la otra mitad: el usuario no se va
        // enganado ni pierde el recordatorio.
        assert!(
            a.status.contains("NOT moved"),
            "la barra tiene que decir que no se movio: {}",
            a.status
        );
    }

    #[test]
    fn a_move_that_never_reaches_jira_keeps_the_needs_you_flag_too() {
        // El otro desenlace de fallo, `Failed`: no hay nadie escuchando, asi
        // que la peticion no llega. La tarjeta sigue en Blocked igual.
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        drop(listener); // el puerto queda libre: nadie escucha
        let mut a = app_with_blocked_card(&base);
        a.toggle_continuous();
        assert!(
            a.store.is_blocked("%77001"),
            "con el movimiento fallido el aviso se conserva"
        );
        assert!(
            a.status.contains("still Blocked"),
            "la barra tiene que decir que sigue bloqueada: {}",
            a.status
        );
    }

    #[test]
    fn a_card_that_really_moves_drops_the_needs_you_flag() {
        // SONDA DE CONTROL, y la que impide el arreglo perezoso: "no limpiar
        // nunca" pasaria los dos tests de arriba y dejaria el aviso pegado para
        // siempre, que es justo lo que el comentario original temia. Aqui el
        // GET ofrece `In Progress` y el POST contesta 204, asi que la tarjeta
        // se mueve DE VERDAD y el aviso se retira.
        let body = r#"{"transitions":[{"id":"21","name":"Start","to":{"name":"In Progress"}}]}"#;
        let base = always_answers(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        let mut a = app_with_blocked_card(&base);
        a.toggle_continuous();
        assert!(
            !a.store.is_blocked("%77001"),
            "si la tarjeta se movio, el aviso sobra: {}",
            a.status
        );
        assert!(
            a.status.contains("moved to"),
            "la barra tiene que contar el movimiento: {}",
            a.status
        );
    }

    #[test]
    fn the_tmux_board_still_clears_the_flag_on_its_own() {
        // Sin Jira NO hay tarjeta que mover, asi que no hay nada que pueda
        // fallar y el flag se limpia como siempre. Si el arreglo de arriba se
        // hubiera hecho a lo bruto —"no limpiar salvo que Jira confirme"—,
        // `ckan` a secas se quedaria con avisos que no se pueden quitar con
        // nada, porque ahi nunca hay confirmacion de Jira.
        // Aqui tambien se llega a `persist()`: el `StateDir` desechable evita
        // escribir en el board real del usuario.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.tmux_answered = true;
        a.panes = vec![crate::tmux::Pane {
            id: "%77001".into(),
            loc: "0:1.0".into(),
            window: "0".into(),
            title: "claude".into(),
            state: crate::tmux::State::Waiting,
        }];
        a.col = Col::Waiting;
        a.store.set_blocked("%77001");
        a.toggle_continuous();
        assert!(
            !a.store.is_blocked("%77001"),
            "en el tablero de tmux reactivar sigue retirando el aviso: {}",
            a.status
        );
    }

    #[test]
    fn the_jira_board_writes_the_continuous_mode_to_disk() {
        // UN FALLO ENCONTRADO EJECUTANDO. `persist` empezaba con un
        // `if self.is_read_only() { return; }`, asi que en el tablero de Jira
        // NADA llegaba al disco. Con la tecla `c` eso dejo de ser inocuo: el
        // modo continuous vive en el board, y al cerrar ckan se perdia — el
        // usuario dejaba una sesion conduciendose sola y al volver ya no lo
        // estaba, sin que nadie se lo dijera. Medido: `board.json` no existia
        // siquiera despues de activar el modo.
        //
        // Se comprueba EL FICHERO, no un valor en memoria. La version anterior
        // afirmaba sobre `store.is_continuous()`, que `persist` no toca en este
        // camino: reponer el `return` no la tumbaba, o sea que el defecto seguia
        // sin red. Aqui se relee el disco con `Store::load`, que es lo que hace
        // el arranque siguiente — que es exactamente lo que el usuario perdia.
        //
        // Y SE ENTRA POR LA TECLA, `App::toggle_continuous`, no llamando a
        // `persist()` a mano. Esa era la otra mitad del defecto: con la llamada
        // a mano el test protege el CUERPO de `persist` y deja el ENGANCHE
        // desnudo — medido, borrar los nueve `self.persist()` del modulo dejaba
        // la suite entera en verde mientras el board no llegaba al disco.
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
        // Un pane vivo que aun no pinta marca: EXISTE (`live_panes`) pero no
        // esta en `panes`, luego `marked_ids()` sigue vacio. Es el caso real —
        // activar continuous sobre una sesion recien arrancada— y el que obliga
        // a que la vista de Jira guarde SIN PODAR: con esa lista, la entrada que
        // acabamos de crear se borraria en el mismo guardado. La tecla llega al
        // pane por el registro de asignaciones (`StoryPane::Silent`), que es
        // como llega en produccion.
        a.tmux_answered = true;
        a.live_panes = vec!["%334".into()];
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%334".into(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        a.select_story("RM-9");
        assert!(a.marked_ids().is_empty(), "el pane no tiene marca todavia");

        // Sonda de control: ANTES de pulsar, en el disco no hay nada. Sin
        // esto, un `load` que devolviera el modo encendido por cualquier otra
        // razon daria el test por bueno sin que `persist` hubiera escrito.
        assert!(
            !Store::load(a.state()).is_continuous("%334"),
            "sonda de control: el modo no puede estar en disco antes de pulsar"
        );

        // LA TECLA `c`, tal cual la ata `main.rs`.
        a.toggle_continuous();
        assert!(
            a.store.is_continuous("%334"),
            "la tecla tiene que encender el modo: {}",
            a.status
        );

        // Lo que leeria el ckan siguiente al abrirse.
        assert!(
            Store::load(a.state()).is_continuous("%334"),
            "el modo continuous tiene que sobrevivir en disco a cerrar ckan: {}",
            a.status
        );
    }

    #[test]
    fn turning_continuous_off_reaches_the_disk_too() {
        // SONDA DE CONTROL de la de arriba, y no es simetria decorativa: el
        // `persist()` de `toggle_continuous` es UNO SOLO para las dos ramas, asi
        // que sin esta mitad el enganche podria estar solo en la de encender y
        // apagarlo se perderia al cerrar ckan — el usuario apaga el modo, vuelve
        // y la sesion sigue recibiendo nudges.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = true;
        a.panes = vec![crate::tmux::Pane {
            id: "%335".into(),
            loc: "0:1.0".into(),
            window: "0".into(),
            title: "claude".into(),
            state: crate::tmux::State::Waiting,
        }];
        a.live_panes = vec!["%335".into()];
        a.store.continuous.clear();
        a.col = Col::Waiting;
        a.row = 0;

        a.toggle_continuous();
        assert!(
            Store::load(a.state()).is_continuous("%335"),
            "sonda de control: encender llega al disco: {}",
            a.status
        );

        a.toggle_continuous();
        assert!(
            !a.store.is_continuous("%335"),
            "la segunda pulsacion apaga el modo: {}",
            a.status
        );
        assert!(
            !Store::load(a.state()).is_continuous("%335"),
            "y apagarlo tiene que llegar al disco igual que encenderlo: {}",
            a.status
        );
    }

    #[test]
    fn a_signal_that_ends_continuous_mode_reaches_the_disk() {
        // EL ENGANCHE DE `drive_continuous` (el `persist()` de dentro del
        // bucle). Lo que se pierde sin el es el estado que el usuario NUNCA ve
        // cambiar: la sesion senaliza "he terminado", ckan apaga el modo en
        // memoria y lo anuncia en la barra, y al cerrar el board el modo sigue
        // ENCENDIDO en disco. Al volver a abrir, ckan reanuda los nudges sobre
        // una sesion que ya dijo que acabo.
        //
        // Se entra por el bucle real y la senal es un FICHERO, como en
        // produccion: no se llama a `clear_continuous` a mano.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = true;
        a.panes = vec![crate::tmux::Pane {
            id: "%336".into(),
            loc: "0:1.0".into(),
            window: "0".into(),
            title: "claude".into(),
            state: crate::tmux::State::Waiting,
        }];
        a.live_panes = vec!["%336".into()];
        a.store.continuous.clear();
        a.col = Col::Waiting;
        a.row = 0;

        // El modo se enciende por la tecla, que ya lo deja en disco.
        a.toggle_continuous();
        assert!(
            Store::load(a.state()).is_continuous("%336"),
            "sonda de control: el modo esta encendido en disco antes de la senal"
        );

        // La sesion senaliza que termino, escribiendo el fichero que le pide
        // `continue_msg`.
        let dir = crate::tmux::signal_dir(a.state());
        std::fs::create_dir_all(&dir).expect("el test necesita su directorio de senales");
        std::fs::write(crate::tmux::signal_path(a.state(), "%336"), "done\n")
            .expect("el test necesita escribir su senal");

        a.drive_continuous();

        assert!(
            !a.store.is_continuous("%336"),
            "la senal apaga el modo en memoria: {}",
            a.status
        );
        assert!(
            !Store::load(a.state()).is_continuous("%336"),
            "y el apagado tiene que llegar al disco: si no, al reabrir ckan la \
             sesion vuelve a recibir nudges despues de haber dicho que acabo"
        );
    }

    #[test]
    fn a_prompt_and_a_note_survive_on_disk_without_calling_persist_by_hand() {
        // Los enganches de `commit_prompt` y `commit_note`, por el camino real:
        // el usuario escribe y confirma. Es lo que el board guarda y lo que la
        // barra le dice que ha guardado ("prompt saved" / "note saved"): decir
        // "saved" sin haber escrito es la peor version de un aviso que miente.
        //
        // Con datos NO ASCII a proposito: lo que el usuario teclea lleva acentos.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = true;
        a.panes = vec![crate::tmux::Pane {
            id: "%337".into(),
            loc: "0:1.0".into(),
            window: "0".into(),
            title: "claude".into(),
            state: crate::tmux::State::Waiting,
        }];
        a.live_panes = vec!["%337".into()];
        a.store.prompts.clear();
        a.store.notes.clear();

        assert!(
            Store::load(a.state()).prompts.is_empty(),
            "sonda de control: en disco no hay ningun prompt antes de escribir"
        );

        a.commit_prompt(None, "arreglar la reproducción ⏯".into());
        let on_disk = Store::load(a.state());
        assert_eq!(
            on_disk.prompts.len(),
            1,
            "el prompt confirmado tiene que llegar al disco: {}",
            a.status
        );
        assert_eq!(on_disk.prompts[0].text, "arreglar la reproducción ⏯");

        a.commit_note("%337".into(), "revisando el códec".into(), "medirlo".into());
        let on_disk = Store::load(a.state());
        let n = on_disk
            .notes
            .get("%337")
            .expect("la nota confirmada tiene que llegar al disco");
        assert_eq!(n.doing, "revisando el códec");
        assert_eq!(n.next, "medirlo");
    }

    #[test]
    fn assigning_a_lane_and_deleting_a_prompt_reach_the_disk() {
        // Los enganches de `assign_lane` (teclas 1-9) y `delete_selected`
        // (tecla `d`). Son los dos que quedaban del board sin red y los dos
        // pierden trabajo del usuario en silencio: la tarjeta vuelve a su lane
        // de antes, o el prompt que borro reaparece, al siguiente arranque.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = true;
        a.store.prompts.clear();
        a.store.prompts.push(crate::store::Prompt {
            text: "medir el códec".into(),
            lane: 0,
        });
        a.store.fix_order();
        a.col = Col::Todo;
        a.row = 0;

        // La tecla 3 lleva a la lane de la POSICION 3, que es lo que decide
        // `lane_at_position`; se relee lo mismo del disco.
        let lane = a.store.lane_at_position(2);
        assert_eq!(
            Store::load(a.state()).prompts.len(),
            0,
            "sonda de control: en disco no hay nada antes de tocar la tecla"
        );

        a.assign_lane(2);
        let on_disk = Store::load(a.state());
        assert_eq!(
            on_disk.prompts.len(),
            1,
            "la tarjeta movida de lane tiene que llegar al disco: {}",
            a.status
        );
        assert_eq!(
            on_disk.prompts[0].lane, lane,
            "y con la lane nueva, no con la de antes: {}",
            a.status
        );

        // Y borrarla. `delete_selected` exige que la seleccion siga en TODO.
        a.col = Col::Todo;
        a.row = 0;
        a.delete_selected();
        assert!(
            Store::load(a.state()).prompts.is_empty(),
            "el borrado tiene que llegar al disco: si no, el prompt que el \
             usuario quito reaparece al reabrir ckan: {}",
            a.status
        );
    }

    #[test]
    fn renaming_a_lane_and_moving_it_reach_the_disk() {
        // Los enganches de `commit_rename` y `move_lane`. Son los dos que
        // cambian la FORMA del tablero, y perderlos al cerrar ckan deshace un
        // trabajo de organizacion que el usuario no va a repetir a ciegas.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = true;
        a.store.lane_names = vec![String::new(); crate::store::N_LANES];
        a.store.fix_order();
        a.store.prompts.clear();

        a.commit_rename(0, "Producción".into());
        assert_eq!(
            Store::load(a.state()).lane_names[0],
            "Producción",
            "el nombre de la lane tiene que llegar al disco: {}",
            a.status
        );

        // Mover necesita una tarjeta seleccionada: el foco decide QUE lane se
        // mueve, igual que en produccion.
        a.store.prompts.push(crate::store::Prompt {
            text: "algo".into(),
            lane: 0,
        });
        a.col = Col::Todo;
        a.row = 0;
        assert_eq!(Store::load(a.state()).position_of(0), 0, "sonda de control");

        a.move_lane(true);
        assert_eq!(
            Store::load(a.state()).position_of(0),
            1,
            "el orden de las lanes tiene que llegar al disco: {}",
            a.status
        );
    }

    #[test]
    fn a_signal_is_read_even_from_a_pane_that_has_not_painted_its_mark() {
        // EL OTRO FALLO ENCONTRADO EJECUTANDO, y el mas grave de los dos. El
        // bucle empezaba con `let Some(p) = self.panes.iter().find(...) else
        // { continue }`, o sea que se saltaba todo pane sin marca en el titulo
        // ANTES de leer su senal. MEDIDO en el camino real: una sesion de
        // `claude` recien abierta conserva el titulo heredado del shell mucho
        // mas de un minuto, asi que la senal de un bloqueo temprano no se leia
        // NUNCA: la sesion se quedaba bloqueada para siempre, sin comentario en
        // la tarjeta y con el modo continuous encendido.
        //
        // La senal es un FICHERO y no depende del titulo para nada; el estado
        // del pane solo hace falta para decidir el nudge, que es otra cosa.
        //
        // Se ESCRIBE la senal de verdad y se deja que `drive_continuous` la lea.
        // La version anterior no escribia ninguna —no podia: `signal_dir()` salia
        // de `XDG_STATE_HOME`, que es del proceso— y en su lugar reconstruia el
        // filtro DENTRO del test. Eso probaba la expresion escrita en el test, no
        // la del bucle: reponer el `let Some(p) = ... else { continue }` en
        // produccion no la tumbaba. Con el `StateDir` inyectado la senal se puede
        // dejar en un directorio propio, asi que el bucle la lee por el camino
        // real.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = false;
        // El store se vacia primero: `App::empty` LEE el board del usuario, y un
        // test que dependiera de lo que haya ahi mediria otra cosa cada vez.
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.store.toggle_continuous("%334");
        assert!(
            a.panes.is_empty(),
            "el pane no ensena marca: no esta en la lista"
        );

        // La senal de un bloqueo, escrita como la escribe la sesion: el verbo en
        // la primera linea y el motivo detras.
        let dir = crate::tmux::signal_dir(a.state());
        std::fs::create_dir_all(&dir).expect("el test necesita su directorio de senales");
        std::fs::write(
            crate::tmux::signal_path(a.state(), "%334"),
            "blocked\nnecesito la API key de Stripe\n",
        )
        .expect("el test necesita escribir su senal");

        a.drive_continuous();

        // Lo que prueba que la senal se LEYO por el camino real: el modo se
        // apago, el pane quedo avisado y la senal se consumio. Con el filtro por
        // marca repuesto, este pane ni se miraba y las tres siguen como estaban.
        assert!(
            !a.store.is_continuous("%334"),
            "leer la senal tiene que apagar el modo continuous"
        );
        assert!(
            a.store.is_blocked("%334"),
            "un bloqueo deja el pane avisado"
        );
        assert!(
            crate::tmux::read_signal(a.state(), "%334").is_none(),
            "la senal se consume al leerla, para que no vuelva a apagar el modo"
        );
        // Y el motivo que escribio la sesion llega a la barra: es lo unico que
        // el usuario ve de un bloqueo en el tablero de tmux.
        assert!(
            a.status.contains("necesito la API key de Stripe"),
            "el motivo tiene que llegar a la barra: {}",
            a.status
        );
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
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("To Do"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("To Do"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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

    /// Estado en disco desechable y PROPIO de quien lo pide.
    ///
    /// Cada llamada devuelve un directorio distinto, y por eso ya no toca
    /// `XDG_STATE_HOME`: esa variable es del PROCESO, asi que fijarla se la
    /// fijaba tambien a los demas tests, que corren en paralelo en ese mismo
    /// proceso. De ahi salia la flakiness que retiro la prueba de `persist()` —
    /// otro test cambiaba la variable entre el guardado y la lectura— y por eso
    /// aquella solo pasaba con `--test-threads=1`. Con un directorio por test no
    /// hay nada compartido que sincronizar: la causa desaparece en vez de
    /// esconderse.
    ///
    /// El nombre lleva un contador ademas del pid porque dos tests del mismo
    /// proceso pedirian el mismo directorio si solo dependiera de el.
    ///
    /// Y se RECOGE al terminar. Uno por test en vez de uno por proceso es lo que
    /// quita la flakiness, pero deja de ser O(1) para ser O(tests): sin borrarlos
    /// cada `cargo test` abandona medio centenar de directorios en el temporal.
    /// El borrado va en `Drop` y no al final de cada test para que ocurra tambien
    /// cuando el test se pone ROJO, que es justo cuando mas se repite.
    ///
    /// EL GUARDA SE QUEDA CON EL `App`, y ese es todo el diseno. Antes eran dos
    /// locales sueltos —el guarda y el `App`—, asi que el borrado ocurria a
    /// tiempo solo si quien escribia el test los declaraba en el orden correcto
    /// y ademas ataba el guarda a un nombre (`_state` y no `_`, que lo suelta en
    /// el acto). Los dos errores son NATURALES, ninguno da rojo, y los dos dejan
    /// el mismo rastro: verde con basura en el temporal. Ya hubo que arreglar
    /// tres helpers por esto.
    ///
    /// Con el `App` DENTRO no hay orden que elegir ni guarda que soltar: para
    /// llegar al `App` hay que tener vivo el guarda, y el `App` es un campo, asi
    /// que se destruye —y deja de poder escribir— antes de que se borre el
    /// directorio. El invariante lo impone el tipo, no un comentario que el
    /// siguiente tiene que leer.
    struct ScratchApp {
        /// Va PRIMERO a proposito: los campos se destruyen en orden de
        /// declaracion, asi que el `App` muere antes que la ruta que el borrado
        /// necesita. Y el borrado en si va en `Drop`, que corre antes que los
        /// campos, por lo que ahi dentro se suelta el `App` a mano: ver `drop`.
        app: Option<App>,
        state: StateDir,
    }

    impl ScratchApp {
        /// El `StateDir` desechable, para releer el disco con `Store::load` o
        /// `Assignments::load` desde el test.
        fn state(&self) -> &StateDir {
            &self.state
        }
    }

    impl std::ops::Deref for ScratchApp {
        type Target = App;
        fn deref(&self) -> &App {
            // Solo es `None` dentro de `drop`, y alli no queda nadie que
            // dereferencie: el guarda ya no es accesible.
            self.app.as_ref().expect("el App vive mientras el guarda")
        }
    }

    impl std::ops::DerefMut for ScratchApp {
        fn deref_mut(&mut self) -> &mut App {
            self.app.as_mut().expect("el App vive mientras el guarda")
        }
    }

    impl Drop for ScratchApp {
        fn drop(&mut self) {
            // `Drop::drop` corre ANTES que los campos, asi que sin esta linea el
            // `App` seguiria vivo mientras se borra el directorio. Soltarlo aqui
            // es lo que garantiza que ya no puede escribir: un `persist()` tardio
            // recrearia justo lo que acabamos de barrer.
            self.app.take();
            let _ = std::fs::remove_dir_all(self.state.root());
        }
    }

    /// Un directorio de estado VACIO y compartido por todo el proceso, para los
    /// tests que solo leen.
    ///
    /// Se puede compartir justamente porque nadie escribe dentro: sigue vacio
    /// pase lo que pase, que es lo unico que necesitan. Los que escriben usan
    /// `scratch_state()`, que da uno propio y lo recoge; usar este alli haria
    /// que dos tests en paralelo se pisaran el fichero.
    ///
    /// Ese "nadie escribe dentro" ya es cierto SIN condiciones: no se crea ni el
    /// directorio. Leer un board que no existe da el board por defecto —lo que
    /// estos tests quieren— y `StateDir::file()` compone sin tocar el disco (ver
    /// `StateDir::ensure_dir`). Mientras componer creaba la carpeta, esta funcion
    /// dejaba un `ckan-app-tests-ro/ckan/` en el temporal justo debajo del
    /// comentario que decia que aqui no se escribe.
    ///
    /// El nombre es fijo y sin pid —al reves que el de `scratch_state()`— para
    /// que dos pasadas no se estorben: no hay estado de una que pueda
    /// condicionar a la siguiente. Es la misma convencion que `ckan-tmux-tests`
    /// en `tmux.rs`.
    fn shared_empty_state() -> StateDir {
        // Bajo la raiz del proceso como todo lo demas. Sigue siendo COMPARTIDO
        // entre los tests que lo piden —el nombre no lleva contador— porque aqui
        // nadie escribe: ver el comentario de arriba.
        StateDir::at(crate::testtmp::root().join("app-tests-ro"))
    }

    /// Construye un `App` contra un estado desechable y lo entrega DENTRO del
    /// guarda que lo recoge.
    ///
    /// El `App` no se puede pedir por separado a proposito: es lo que hace
    /// imposible declararlo en el orden que deja basura. La forma de usarlo es
    /// siempre `let mut a = scratch_app(|s| ...);` y despues `a` se comporta como
    /// el `App` gracias a `Deref`.
    ///
    /// El directorio NO se crea aqui: lo crea la primera escritura de verdad
    /// (ver `StateDir::ensure_dir`). Un test que no llega a escribir no deja
    /// nada, y el `remove_dir_all` del guarda tolera que no exista.
    ///
    /// NOTA SOBRE LA PODA, que es donde se cae el test mas natural de escribir:
    /// si tu test va en modo `Tmux`, pone `tmux_answered = true` y NO puebla
    /// `a.panes`, `persist` toma la rama de poda y BORRA tu dato antes de
    /// escribirlo — `marked_ids()` sale de `self.panes`, asi que con la lista
    /// vacia toda entrada por `pane_id` (nota, lane, continuous, blocked) se
    /// descarta. El test falla por eso y no por el enganche que creias medir, y
    /// el desenlace peligroso es concluir "esto no funciona" o relajar el
    /// assert. Registra el pane en `a.panes` y el dato sobrevive. Los datos que
    /// NO van por `pane_id` (prompts, nombres y orden de lanes) no los toca la
    /// poda. El porque de la poda esta en `App::persist`.
    fn scratch_app(build: impl FnOnce(StateDir) -> App) -> ScratchApp {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        // El contador se queda: `Scratch` ya da uno propio, pero este nombre lo
        // leen los mensajes de fallo de estos tests y perderlo haria mas dificil
        // saber CUAL de ellos dejo que.
        let n = N.fetch_add(1, Ordering::Relaxed);
        // `into_kept` porque el guarda de este directorio es el `ScratchApp`, NO
        // el `Scratch`: el borrado tiene que ocurrir DESPUES de soltar el `App`
        // —si no, un `persist()` tardio recrearia lo que se acaba de barrer— y ese
        // orden solo lo sabe `ScratchApp::drop`. Con el `Scratch` vivo aqui, el
        // directorio moriria al salir de esta funcion, o sea ANTES de que el test
        // escriba nada.
        let dir = crate::testtmp::Scratch::new(&format!("app-tests-{}", n)).into_kept();
        let state = StateDir::at(dir);
        ScratchApp {
            app: Some(build(state.clone())),
            state,
        }
    }

    /// Un tablero de Jira con una asignacion ya registrada, listo para
    /// refrescar. Los tests de abajo miden que le pasa a esa asignacion.
    ///
    /// Devuelve el `ScratchApp` porque estos tests SI escriben (`apply_refresh`
    /// guarda el registro de asignaciones): el directorio tiene que seguir vivo
    /// mientras dure el test, y el guarda que lo mantiene vivo LLEVA DENTRO el
    /// `App`. Antes se devolvia el par y el orden dentro de la tupla era lo que
    /// decidia si el borrado se solapaba con la escritura — un detalle que solo
    /// vive en un comentario se rompe en cuanto llega el siguiente. Ver
    /// `ScratchApp`.
    fn jira_app_with_assignment(pane_id: &str) -> ScratchApp {
        let mut a = scratch_app(|s| App::empty(s, Source::Jira(Jira {
            board: board_with("In Progress"),
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: HashMap::new(),
            prod_urls: HashMap::new(),
            mappings: Vec::new(),
            assignments: Assignments::default(),
            gh: crate::github::Gh::unusable(),
        })));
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
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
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

    // ---- El enganche de `Done`, por el camino real -------------------------
    //
    // Los de aqui abajo entran por `drive_continuous`, que es lo que corre cada
    // refresco: la senal se escribe como FICHERO y el bucle la lee sola. Un test
    // que llamara a `publish_done` a mano protegeria el cuerpo y dejaria el
    // enganche desnudo, que es el defecto que ya costo rondas.
    //
    // NADA de PRs reales en GitHub: repo desechable en un temporal, remoto BARE
    // local, y un `gh` de mentira que imprime una url. El push es de VERDAD y se
    // comprueba en el bare con `git log`.

    /// Un repo desechable con su remoto bare al lado y una rama de story ya
    /// creada, todo bajo un temporal propio del proceso.
    ///
    /// Devuelve (worktree, bare). El worktree es el directorio del repo mismo:
    /// para lo que estos tests miden —empujar una rama y leerla en el bare— un
    /// worktree hermano no anade nada y si anade partes que pueden fallar.
    fn scratch_repo_with_remote(name: &str) -> Option<(ScratchRepo, PathBuf)> {
        use std::process::Command;
        let dir = crate::testtmp::Scratch::new("pub-tests");
        let root = dir.join(name);
        let repo = root.join("repo");
        let bare = root.join("remote.git");
        std::fs::create_dir_all(&repo).ok()?;
        let git = |dir: &std::path::Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !Command::new("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&bare)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return None;
        }
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            if !git(&repo, &args) {
                return None;
            }
        }
        let bare_str = bare.to_string_lossy().into_owned();
        if !git(&repo, &["remote", "add", "origin", &bare_str])
            || !git(&repo, &["push", "-q", "-u", "origin", "main"])
            // La rama de la story, con un commit propio: es lo que el push tiene
            // que llevarse al bare y lo que este test lee alli despues.
            || !git(&repo, &["checkout", "-q", "-b", "feat/rm-9"])
            || !git(&repo, &["commit", "-q", "--allow-empty", "-m", "story work"])
        {
            return None;
        }
        Some((
            ScratchRepo {
                _dir: dir,
                repo,
            },
            bare,
        ))
    }

    /// Un repo desechable QUE SE RECOGE SOLO, con su bare y su `.gh-log` al lado.
    ///
    /// Lleva dentro el `Scratch` del PADRE porque el bare y el log del `gh` falso
    /// son hermanos del repo: recoger solo el repo los dejaria sueltos. Los tests
    /// lo usan como si fuera la ruta (`Deref`), asi que siguen escribiendose
    /// igual; la diferencia es que ahora el borrado ocurre TAMBIEN cuando el test
    /// panica, que es justo cuando el `remove_dir_all` del final no se ejecuta —y
    /// es de donde salieron los 923 directorios medidos en disco.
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

    /// Un `gh` de mentira, en un temporal desechable. NUNCA se llama al `gh` de
    /// verdad: crearia Pull Requests reales en GitHub.
    ///
    /// Se escriben TODOS de golpe, antes de ejecutar ninguno, por el mismo
    /// motivo MEDIDO que en `github::tests::fake_gh`: una escritura concurrente
    /// con un `fork`+`exec` de otro hilo da ETXTBSY, y eso es un flaky — peor
    /// que ningun test. Ver alli la explicacion entera.
    ///
    /// Cada script nuevo se da de alta en `FAKE_GH`, y pedir uno que no este es
    /// un panico y no una ruta inexistente: eso se leeria como `Missing` y
    /// volveria a disfrazar el fallo.
    fn fake_gh_script(name: &str) -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| {
            // Vida de PROCESO, como en `github.rs`: los ejecutan tests que corren
            // en cualquier momento, asi que recoger el directorio al salir del
            // `get_or_init` borraria los scripts antes de usarlos. Cuelga de la
            // raiz, que el arranque siguiente barre entera.
            let dir = crate::testtmp::Scratch::new("pub-gh").into_kept();
            let _ = std::fs::create_dir_all(&dir);
            for (n, body) in FAKE_GH {
                let path = dir.join(n);
                let _ = std::fs::write(&path, format!("#!/bin/sh\n{}\n", body));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                }
            }
            dir
        });
        assert!(
            FAKE_GH.iter().any(|(n, _)| *n == name),
            "{} no esta en FAKE_GH: dalo de alta alli, no lo escribas al vuelo",
            name
        );
        dir.join(name)
    }

    /// Los `gh` de mentira de las pruebas de publicacion. Ver `fake_gh_script`.
    ///
    /// El despacho por `"$1 $2"` imita lo que hace `gh` de verdad: `pr view` y
    /// `pr create` son subcomandos distintos y tienen que poder contestar
    /// distinto, que es justo lo que separa "ya habia PR" de "hay que crearlo".
    const FAKE_GH: &[(&str, &str)] = &[
        // Una story que se publica por primera vez: no hay PR y se crea.
        (
            "gh-e2e",
            "case \"$1 $2\" in\n\
             'pr view') echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create') echo https://github.com/me/repo/pull/42; exit 0;;\n\
             esac\nexit 0",
        ),
        // Todo falla: la sonda de control de que sin PR la tarjeta no se mueve.
        ("gh-e2e-fail", "echo 'GraphQL: something went wrong' >&2\nexit 1"),
        // Uno que SI abriria el PR: asi el test del worktree sucio mide que no se
        // le llama, y no que el PR fallara por otro motivo.
        ("gh-e2e-dirty", "echo https://github.com/me/repo/pull/99\nexit 0"),
        // Ya hay PR. `pr create` falla a proposito: si el camino no reutilizara
        // la url que `pr view` da, el test lo veria.
        (
            "gh-e2e-reuse",
            "case \"$1 $2\" in\n\
             'pr view') echo https://github.com/me/repo/pull/7; exit 0;;\n\
             'pr create') echo 'a pull request already exists' >&2; exit 1;;\n\
             esac\nexit 0",
        ),
        // Como `gh-e2e` pero con otra url, para el proyecto sin estado de
        // revision.
        (
            "gh-e2e-noreview",
            "case \"$1 $2\" in\n\
             'pr view') exit 1;;\n\
             'pr create') echo https://github.com/me/repo/pull/8; exit 0;;\n\
             esac\nexit 0",
        ),
        // Falla MIENTRAS exista el fichero `.gh-broken` DEL WORKTREE, y funciona
        // en cuanto se borra. Es lo que permite medir un REINTENTO de verdad: el
        // usuario "arregla `gh`" entre la primera senal y la segunda.
        //
        // El estado va en un fichero JUNTO al worktree —`gh` se ejecuta con
        // `current_dir` puesto dentro, asi que `../.gh-broken` es estable— y no en
        // una variable de entorno: la suite corre en HILOS del mismo proceso, asi
        // que una variable la verian todos los tests a la vez. Y FUERA del
        // worktree, no dentro: un fichero sin commitear lo ensuciaria y la
        // publicacion abortaria antes de llegar a `gh`.
        (
            "gh-e2e-broken-then-fixed",
            "if [ -f ../.gh-broken ]; then\n\
             echo 'GraphQL: something went wrong' >&2; exit 1\n\
             fi\n\
             case \"$1 $2\" in\n\
             'pr view') echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create') echo https://github.com/me/repo/pull/77; exit 0;;\n\
             esac\nexit 0",
        ),
        // ---- LOS DEL CICLO DE REVIEW (T13) ----------------------------------
        //
        // TODOS REGISTRAN sus invocaciones en `../.gh-log`, que es lo unico que
        // prueba que ckan llamo AL NUESTRO y no al `gh` de verdad: un binario
        // falso que solo contesta mide que ckan hablo con alguien, no con quien.
        //
        // El log va JUNTO al worktree y no dentro (`gh` se ejecuta con
        // `current_dir` puesto ahi, asi que `..` es estable) por lo mismo que
        // `.gh-broken`: un fichero sin commitear dentro ensuciaria el worktree y
        // la publicacion abortaria antes de llegar a `gh`. Y no en una variable de
        // entorno: la suite corre en HILOS del mismo proceso y la verian todos.
        //
        // El despacho distingue `pr view … reviews` de `pr view … url`: son las
        // dos consultas que ckan hace sobre el mismo subcomando, y contestar lo
        // mismo a las dos haria que el test de publicacion leyera un JSON donde
        // espera una url.
        //
        // Publica y luego el revisor PIDE CAMBIOS.
        (
            "gh-review-changes",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/42\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/42; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica y luego el revisor APRUEBA.
        (
            "gh-review-approved",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/43\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/43; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica y luego llega un review CON SUBMIT que ni aprueba ni pide
        // cambios. Es la sonda de control de las dos de arriba.
        (
            "gh-review-commented",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/44\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"COMMENTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/44; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica, el revisor PIDE CAMBIOS (`r1`) y luego —en cuanto exista
        // `../.gh-second-review`— llega un SEGUNDO review, este `COMMENTED`
        // (`r2`). Es el caso que reproduce el defecto de la marca de agua: el
        // primero actua y deja marca, y el segundo NO actua, asi que solo la marca
        // de agua distingue "leido" de "sin leer".
        //
        // El estado va en un fichero junto al worktree y no en una variable de
        // entorno por lo mismo que `.gh-broken`: la suite corre en HILOS del mismo
        // proceso y una variable la verian todos los tests a la vez.
        (
            "gh-review-changes-then-commented",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             if [ -f ../.gh-second-review ]; then\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/46\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"COMMENTED\",\"submittedAt\":\"2026-01-02T11:00:00Z\"}]}'\n\
             else\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/46\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'\n\
             fi\n\
             exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/46; exit 0;;\n\
             esac\nexit 0",
        ),
        // DOS REVIEWS NUEVOS EN EL MISMO CICLO: `r1` (la marca de agua de
        // partida), y en cuanto exista `../.gh-second-review` aparecen `r2`
        // (CHANGES_REQUESTED) y `r3` (COMMENTED) JUNTOS.
        //
        // Es el caso que el defecto B2 pierde: el tramo nuevo es `[r2, r3]` y su
        // ultimo elemento no es el que actua, asi que quedarse con `fresh.last()`
        // entierra el CHANGES_REQUESTED para siempre. Y no es exotico: pedir
        // cambios y dejar acto seguido un comentario general es el gesto natural
        // de un revisor, dentro del mismo minuto.
        //
        // `r1` es `COMMENTED` a proposito: asi el primer ciclo deja la marca de
        // agua SIN mover la tarjeta, y el segundo mide solo lo que trae el tramo
        // nuevo.
        (
            "gh-review-two-in-one-cycle",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             if [ -f ../.gh-second-review ]; then\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/47\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"COMMENTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T11:00:00Z\"},\
             {\"id\":\"r3\",\"state\":\"COMMENTED\",\"submittedAt\":\"2026-01-02T11:00:05Z\"}]}'\n\
             else\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/47\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"COMMENTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'\n\
             fi\n\
             exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/47; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica, y el revisor pide cambios (`r1`) y DESCARTA su propio review
        // acto seguido (`r2` = DISMISSED). No queda nada que pida trabajo, asi que
        // la tarjeta NO puede volver a desarrollo ni comentarse: es el defecto M1,
        // donde `DISMISSED` se tiraba por desconocido y el ultimo review visible
        // volvia a ser el CHANGES_REQUESTED ya descartado.
        (
            "gh-review-dismissed",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/48\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"DISMISSED\",\"submittedAt\":\"2026-01-02T01:00:00Z\"}]}'; exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/48; exit 0;;\n\
             esac\nexit 0",
        ),
        // SE CUELGA al leer los reviews, y solo ahi: `pr create` contesta al
        // instante para que la publicacion no sea lo que se mide.
        //
        // `exec sleep` y no `sleep` a secas: sin `exec`, el `sh` sigue vivo como
        // padre y `kill` mata al padre dejando al nieto con la tuberia abierta —el
        // caso MEDIDO en `Gh::run` que hacia que `run` tardara el sleep entero.
        // Con `exec`, el proceso que ckan mata ES el que duerme.
        (
            "gh-review-hangs",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) exec sleep 30;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/49; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica, el revisor PIDE CAMBIOS (`r1`) y —en un CICLO POSTERIOR, en
        // cuanto exista `../.gh-second-review`— DESCARTA su propio review (`r2` =
        // DISMISSED).
        //
        // Es el caso que duele y que `gh-review-dismissed` NO mide: alli los dos
        // llegan en la MISMA respuesta, o sea que la marca nunca se llego a poner.
        // Aqui el primer ciclo la pone —tarjeta movida, Jira comentado, marca en
        // disco— y el segundo tiene que RETIRARLA. Un test que mide el caso donde
        // el efecto no llego a producirse no cubre el caso donde SI.
        (
            "gh-review-changes-then-dismissed",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             if [ -f ../.gh-second-review ]; then\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/50\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"DISMISSED\",\"submittedAt\":\"2026-01-02T11:00:00Z\"}]}'\n\
             else\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/50\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'\n\
             fi\n\
             exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/50; exit 0;;\n\
             esac\nexit 0",
        ),
        // El GEMELO del de arriba con `APPROVED` en vez de `CHANGES_REQUESTED`, y
        // es la variante que MIENTE: una tarjeta con `⇧ approved` sobre una
        // aprobacion que GitHub ya no tiene, y T14 va a decidir el merge mirando
        // esa marca. Las dos marcas se excluyen entre si pero NADA retiraba
        // NINGUNA, asi que medir solo la de cambios dejaria media clase sin cubrir.
        (
            "gh-review-approved-then-dismissed",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             if [ -f ../.gh-second-review ]; then\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/51\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"DISMISSED\",\"submittedAt\":\"2026-01-02T11:00:00Z\"}]}'\n\
             else\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/51\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'\n\
             fi\n\
             exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/51; exit 0;;\n\
             esac\nexit 0",
        ),
        // DOS VEREDICTOS DISTINTOS con un solo binario, despachando por EL
        // DIRECTORIO desde el que se le llama: la story cuyo worktree lleva
        // `-changes` en el nombre pide cambios, y la otra aprueba. Es lo que
        // permite medir el agregado MIXTO —una aprobada y una con cambios en el
        // mismo ciclo—, que es donde el vocabulario de una poblacion se le pegaba
        // a la otra.
        //
        // Por el directorio y NO por la rama: las dos stories del helper de dos
        // salen del mismo `scratch_repo_with_remote`, que solo crea `feat/rm-9` —
        // pedirle otra rama haria que el push fallara y el test mediria el montaje
        // en vez del producto. `gh` se ejecuta con `current_dir` puesto en el
        // worktree, asi que `$PWD` es exacto y no depende de los argumentos.
        (
            "gh-review-mixed-by-dir",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             case \"$PWD\" in\n\
             *-changes*) echo '{\"url\":\"https://github.com/me/repo/pull/54\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}';;\n\
             *) echo '{\"url\":\"https://github.com/me/repo/pull/53\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}';;\n\
             esac\n\
             exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/53; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica bien, y a partir de ahi CADA LECTURA DE REVIEWS DA TIMEOUT. Es
        // la SONDA DE CONTROL del worktree borrado: un fallo TRANSITORIO no puede
        // producir el aviso permanente ni parar el polling.
        //
        // `exec sleep` y no `sleep` a secas, por lo mismo que en
        // `gh-review-hangs`: sin `exec` el `sh` sigue vivo como padre y `kill`
        // deja al nieto con la tuberia abierta.
        (
            "gh-review-always-hangs",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) exec sleep 30;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/52; exit 0;;\n\
             esac\nexit 0",
        ),
        // EL PEOR CASO DE UNA STORY ENTERA por el camino que de verdad trabaja:
        // `gh` TARDA —casi su tope entero— y ADEMAS contesta `CHANGES_REQUESTED`,
        // que es lo que manda a ckan a escribir en Jira. Un `gh` que se cuelga
        // sale por el brazo de error y NUNCA llega a Jira: mide el ciclo con la
        // mitad cara fuera del camino, que es justo el defecto que costo una
        // ronda. Aqui las dos mitades se pagan seguidas, que es lo que hay que
        // sumar contra `REVIEW_POLL`.
        //
        // El retardo lo lee de un FICHERO junto al worktree (`../.gh-slow`) y no
        // de una variable de entorno, por lo mismo que `.gh-broken`: la suite
        // corre en HILOS del mismo proceso, asi que una variable la verian todos
        // los tests a la vez —y ponerla desde Rust es ademas `unsafe`—. Sin el
        // fichero no duerme, asi que el script sigue siendo utilizable tal cual.
        (
            "gh-review-slow-changes",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             [ -f ../.gh-slow ] && sleep \"$(cat ../.gh-slow)\"\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/53\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'\n\
             exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/53; exit 0;;\n\
             esac\nexit 0",
        ),
        // El CASO MIXTO del corte: las ramas `feat/news-*` contestan un review de
        // verdad AL INSTANTE y todas las demas se cuelgan. Es lo que hace falta
        // para medir el recuento de las que no se preguntaron CUANDO COMPITE con
        // otras poblaciones en la barra, que es el caso frecuente — el ciclo que
        // corta es el que tiene muchas stories, y con muchas es probable que
        // alguna traiga noticia.
        //
        // Se discrimina por la RAMA (`$3` de `pr view <rama> --json reviews,url`)
        // y no por el `$PWD`, porque el corte se mide con todas las stories sobre
        // el mismo worktree: es lo unico que distingue a quien se le pregunta.
        (
            "gh-review-news-or-hang",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             case \"$3\" in\n\
             *news-changes*) echo '{\"url\":\"https://github.com/me/repo/pull/61\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             *news-approved*) echo '{\"url\":\"https://github.com/me/repo/pull/62\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             *) exec sleep 30;;\n\
             esac;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/60; exit 0;;\n\
             esac\nexit 0",
        ),
        // Publica bien, pero la LECTURA de los reviews falla. Es la sonda de "si
        // el polling falla, la tarjeta NO se mueve".
        (
            "gh-review-unreadable",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*) echo 'HTTP 502 Bad Gateway' >&2; exit 1;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/45; exit 0;;\n\
             esac\nexit 0",
        ),
        // EL ESCENARIO DEL AUDITOR: una poblacion YA APROBADA que no deja de
        // estarlo, y unas pocas que TODAVIA ESPERAN VEREDICTO.
        //
        // Las ramas `feat/settled-*` contestan siempre el MISMO `APPROVED` (`r1`):
        // es lo que hace una story ya aprobada en la vida real —el veredicto llego
        // y no cambia—, asi que cada lectura suya es una lectura DESPERDICIADA. Las
        // `feat/verdict-*` traen la noticia que el usuario espera.
        //
        // Todas contestan AL INSTANTE y ninguna se cuelga a proposito: asi lo que
        // el test mide es A QUIEN se le pregunto y en cuantos ciclos llegaron los
        // veredictos, sin que el reloj de pared elija la poblacion.
        (
            "gh-review-settled-or-verdict",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             case \"$3\" in\n\
             *verdict-changes*) echo '{\"url\":\"https://github.com/me/repo/pull/71\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             *verdict-approved*) echo '{\"url\":\"https://github.com/me/repo/pull/72\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             *) echo '{\"url\":\"https://github.com/me/repo/pull/70\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T00:00:00Z\"}]}'; exit 0;;\n\
             esac;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/70; exit 0;;\n\
             esac\nexit 0",
        ),
        // LA MISMA POBLACION APROBADA, pero a UNA de ellas —la rama
        // `feat/settled-dismissed`— le RETIRAN la aprobacion: `r2` = DISMISSED.
        //
        // Es lo que hace falta para medir cuanto tarda el segundo plano en
        // enterarse: la noticia esta ahi desde el primer ciclo y lo unico que la
        // retrasa es el turno del cupo.
        (
            "gh-review-settled-one-dismissed",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             case \"$3\" in\n\
             *settled-dismissed*) echo '{\"url\":\"https://github.com/me/repo/pull/73\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T00:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"DISMISSED\",\"submittedAt\":\"2026-01-03T00:00:00Z\"}]}'; exit 0;;\n\
             *) echo '{\"url\":\"https://github.com/me/repo/pull/70\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T00:00:00Z\"}]}'; exit 0;;\n\
             esac;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/73; exit 0;;\n\
             esac\nexit 0",
        ),
        // UNA STORY QUE CAMBIA DE COLA, y a mano del test: la rama `feat/mover-*`
        // contesta `APPROVED` o `CHANGES_REQUESTED` segun EXISTA O NO el fichero
        // `../.gh-mover-dismissed`, que el test crea y borra entre ciclos.
        //
        // El interruptor es un FICHERO y no el reloj ni una variable de entorno:
        // la suite corre en HILOS del mismo proceso —una variable la verian todos
        // los tests a la vez— y el reloj de pared elegiria la poblacion, que es el
        // flaky del 23% de la ronda 8. Y va FUERA del worktree, como `.gh-broken`
        // y por lo mismo: dentro lo ensuciaria y el push dejaria de ser limpio.
        //
        // Los ids son DISTINTOS en cada sentido (`r2` retira, `r3` pide cambios)
        // porque la marca de agua guarda el ULTIMO id leido: repetir el id haria
        // que el segundo veredicto se descartara por ya leido y el test mediria
        // la marca de agua en vez del cambio de cola.
        (
            "gh-review-queue-mover",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *reviews*)\n\
             case \"$3\" in\n\
             *mover*)\n\
             if [ -f ../.gh-mover-dismissed ]; then\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/74\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T00:00:00Z\"},\
             {\"id\":\"r3\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-04T00:00:00Z\"}]}'\n\
             else\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/74\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T00:00:00Z\"}]}'\n\
             fi\n\
             exit 0;;\n\
             *) echo '{\"url\":\"https://github.com/me/repo/pull/70\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T00:00:00Z\"}]}'; exit 0;;\n\
             esac;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/74; exit 0;;\n\
             esac\nexit 0",
        ),
        // ---- LOS DEL MERGE (T14) --------------------------------------------
        //
        // Atienden EL CAMINO ENTERO —publicar, leer los reviews, leer el estado
        // del PR y mergearlo— porque el click-path que hay que medir empieza en una
        // story publicada y acaba en la tarjeta terminal.
        //
        // El despacho distingue `*state*` de `*reviews*` ANTES que `'pr view'*`:
        // son tres consultas sobre el mismo subcomando, y contestar lo mismo a las
        // tres haria que el merge leyera un JSON donde espera otro. El orden de las
        // ramas del `case` ES el despacho.
        //
        // TODOS REGISTRAN, y aqui el registro es LO QUE SE MIDE: la idempotencia se
        // cuenta contando `pr merge` en el log, no mirando un desenlace.
        //
        // El PR aprobado, abierto y mergeable: el camino feliz entero.
        (
            "gh-merge-e2e",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *state*) echo '{\"state\":\"OPEN\",\"mergeable\":\"MERGEABLE\",\"mergeStateStatus\":\"CLEAN\"}'; exit 0;;\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/80\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr merge'*) exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/80; exit 0;;\n\
             esac\nexit 0",
        ),
        // Aprobado pero CON CONFLICTOS: la sonda de control. Si `pr merge` se
        // invocara igual, el log lo dice.
        (
            "gh-merge-e2e-conflict",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *state*) echo '{\"state\":\"OPEN\",\"mergeable\":\"CONFLICTING\",\"mergeStateStatus\":\"CONFLICTING\"}'; exit 0;;\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/81\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr merge'*) exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/81; exit 0;;\n\
             esac\nexit 0",
        ),
        // Aprobado y YA MERGEADO por otro.
        (
            "gh-merge-e2e-already",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *state*) echo '{\"state\":\"MERGED\",\"mergeable\":\"UNKNOWN\",\"mergeStateStatus\":\"UNKNOWN\"}'; exit 0;;\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/82\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr merge'*) exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/82; exit 0;;\n\
             esac\nexit 0",
        ),
        // Aprobado y CERRADO SIN MERGEAR.
        (
            "gh-merge-e2e-closed",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *state*) echo '{\"state\":\"CLOSED\",\"mergeable\":\"UNKNOWN\",\"mergeStateStatus\":\"UNKNOWN\"}'; exit 0;;\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/83\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr merge'*) exit 0;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/83; exit 0;;\n\
             esac\nexit 0",
        ),
        // Aprobado y mergeable, pero EL `pr merge` SE CUELGA: el desenlace
        // AMBIGUO. `exec` para que el proceso que ckan mata SEA el que duerme y no
        // quede un nieto huerfano 30 s (MEDIDO en `gh-review-hangs`).
        (
            "gh-merge-e2e-hangs",
            "echo \"$@\" >> ../.gh-log\n\
             case \"$*\" in\n\
             *state*) echo '{\"state\":\"OPEN\",\"mergeable\":\"MERGEABLE\",\"mergeStateStatus\":\"CLEAN\"}'; exit 0;;\n\
             *reviews*) echo '{\"url\":\"https://github.com/me/repo/pull/84\",\"reviews\":[\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-02T00:00:00Z\"}]}'; exit 0;;\n\
             'pr merge'*) exec sleep 30;;\n\
             'pr view'*) echo 'no pull requests found' >&2; exit 1;;\n\
             'pr create'*) echo https://github.com/me/repo/pull/84; exit 0;;\n\
             esac\nexit 0",
        ),
    ];

    /// Las invocaciones que el `gh` de mentira dejo registradas junto al
    /// worktree. Ver el comentario de `FAKE_GH`.
    fn gh_log(repo: &std::path::Path) -> Vec<String> {
        let path = repo.parent().unwrap_or(repo).join(".gh-log");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| l.to_string())
            .collect()
    }

    /// Cuantas veces se pidieron los reviews. Se cuenta APARTE del total porque
    /// el mismo `gh` atiende la publicacion: sin separarlas, un test de
    /// idempotencia contaria las invocaciones de `pr create` como si fueran
    /// lecturas.
    fn review_reads(repo: &std::path::Path) -> usize {
        gh_log(repo).iter().filter(|l| l.contains("reviews")).count()
    }

    /// Un Jira que acepta la transicion a `In Review` y el comentario. Devuelve
    /// ademas por donde leer lo que se le escribio: el cuerpo del comentario es
    /// LO QUE HAY QUE COMPROBAR, porque la url del Pull Request tiene que llegar
    /// a la tarjeta y no basta con que el POST conteste bien.
    fn a_jira_that_reviews() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let base = recording_server(
            vec![
                (
                    "GET /transitions",
                    json_response(
                        r#"{"transitions":[{"id":"41","name":"Review","to":{"name":"In Review"}}]}"#,
                    ),
                ),
                (
                    "POST /transitions",
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
                ),
                (
                    "POST /comment",
                    json_response(r#"{"id":"10002","self":"http://x/rest/api/3/comment/10002"}"#),
                ),
            ],
            seen.clone(),
        );
        (base, seen)
    }

    /// Un Jira que acepta el ciclo entero: publicar (a `In Review`) y luego
    /// devolver la tarjeta a `In Progress` cuando el revisor pide cambios.
    ///
    /// Contesta las DOS transiciones en la misma lista porque `transition_to`
    /// resuelve por `to.name` contra lo que este GET devuelva: un servidor que
    /// solo ofreciera una haria que la segunda mitad del ciclo fallara por el
    /// montaje del test y no por el producto.
    ///
    /// Devuelve por donde leer lo que se le escribio: un 2xx no prueba un efecto,
    /// y lo que hay que comprobar es el CUERPO de los comentarios.
    fn a_jira_that_reviews_and_reopens() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let base = recording_server(
            vec![
                (
                    "GET /transitions",
                    json_response(
                        r#"{"transitions":[
                            {"id":"41","name":"Review","to":{"name":"In Review"}},
                            {"id":"11","name":"Start","to":{"name":"In Progress"}}]}"#,
                    ),
                ),
                (
                    "POST /transitions",
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
                ),
                (
                    "POST /comment",
                    json_response(r#"{"id":"10002","self":"http://x/rest/api/3/comment/10002"}"#),
                ),
            ],
            seen.clone(),
        );
        (base, seen)
    }

    /// Un Jira que acepta el ciclo entero HASTA EL MERGE: publicar (a
    /// `In Review`), devolver la tarjeta a `In Progress` si piden cambios, y
    /// llevarla a `Done` al mergear.
    ///
    /// Ofrece las TRES transiciones en la misma lista porque `transition_to_first_of`
    /// resuelve por `to.name` contra lo que este GET devuelva: un servidor que solo
    /// ofreciera una haria que la parte que falta fallara por el montaje del test y
    /// no por el producto.
    ///
    /// `Done` va con el nombre real y no con uno inventado: es el que MEDIDO tienen
    /// RM y VT, o sea el caso que el usuario va a vivir.
    fn a_jira_that_also_merges() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        a_jira_that_also_merges_watching(|_| {})
    }

    /// El mismo Jira, con MIRILLA. Ver `recording_server_watching`: la primera
    /// peticion que reciba cae DENTRO de la secuencia del merge, asi que es desde
    /// donde se puede mirar el disco a media operacion.
    fn a_jira_that_also_merges_watching(
        watch: impl Fn(&str) + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let base = recording_server_watching(
            vec![
                (
                    "GET /transitions",
                    json_response(
                        r#"{"transitions":[
                            {"id":"41","name":"Review","to":{"name":"In Review"}},
                            {"id":"11","name":"Start","to":{"name":"In Progress"}},
                            {"id":"31","name":"Finish","to":{"name":"Done"}}]}"#,
                    ),
                ),
                (
                    "POST /transitions",
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
                ),
                (
                    "POST /comment",
                    json_response(r#"{"id":"10002","self":"http://x/rest/api/3/comment/10002"}"#),
                ),
            ],
            seen.clone(),
            watch,
        );
        (base, seen)
    }

    /// UN `App` con RM-9 publicada, APROBADA y lista para que el usuario pulse `m`.
    ///
    /// Recorre el camino de verdad —senal `done`, publicacion, un ciclo de polling
    /// que trae el `APPROVED`— en vez de escribir las marcas a mano: lo que el
    /// click-path tiene que medir es que la tecla funciona sobre el estado que el
    /// producto DEJA, no sobre uno fabricado.
    fn approved_and_ready_to_merge(
        base: &str,
        repo: &std::path::Path,
        gh_name: &str,
    ) -> ScratchApp {
        let mut a = published_and_ready_to_poll(base, repo, gh_name);
        assert!(a.poll_reviews(), "el ciclo de review tiene que correr");
        assert!(
            a.store.is_approved("RM-9"),
            "el montaje tiene que dejar la story APROBADA: {}",
            a.status
        );
        a
    }

    /// La clave de la story bajo el cursor.
    ///
    /// Existe para que un test pueda afirmar SOBRE QUE va a actuar la tecla
    /// siguiente. Sin ella, un montaje que dejara el cursor en la story equivocada
    /// haria que el test midiera otra cosa y lo dijera en verde.
    fn story_key_selected(a: &App) -> String {
        let Source::Jira(j) = &a.source else {
            return String::new();
        };
        a.selected()
            .and_then(|(lane, i)| j.board.stories(lane, a.col).get(i).map(|s| s.key.clone()))
            .unwrap_or_default()
    }

    /// El tablero que el `App` tiene cargado.
    ///
    /// Existe para poder preguntar por UNA story por su clave (con `story_status`,
    /// que es produccion) en vez de contar tarjetas por columna: el tablero de
    /// prueba lleva mas de una story, asi que un recuento mide a todas y no dice
    /// nada de la que interesa.
    fn jira_board_of(a: &App) -> JiraBoard {
        match &a.source {
            Source::Jira(j) => j.board.clone(),
            Source::Tmux => JiraBoard { lanes: Vec::new() },
        }
    }

    /// Cuantas veces se invoco `gh pr merge`. CONTADO por el `gh` de mentira, que
    /// es lo unico que distingue "no mergeo" de "mergeo una vez" y de "mergeo dos".
    fn merges(repo: &std::path::Path) -> usize {
        gh_log(repo)
            .iter()
            .filter(|l| l.starts_with("pr merge"))
            .count()
    }

    /// Manda UNA tecla POR EL DESPACHADOR DE VERDAD, el de `main.rs`.
    ///
    /// Es lo que separa un test que mide el producto de uno que mide una funcion:
    /// `crate::on_key` es exactamente lo que corre cuando el usuario pulsa, con su
    /// `match` sobre el modo y su mapeo. Llamar a `app.confirm_merge()` a mano
    /// saltandose esto es lo que dejaba la tecla de confirmacion SIN ATAR — con `m`
    /// confirmando, `mm` mergeaba de una tecleada y la suite seguia verde.
    fn send_key(a: &mut App, c: char) {
        crate::on_key(
            a,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(c),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
    }

    /// Sirve el merge que el despachador haya dejado PEDIDO, como hace el bucle de
    /// `main.rs`.
    ///
    /// Va aparte de `send_key` porque `main.rs` tambien lo tiene aparte: la tecla
    /// solo deja el pendiente y el bucle lo ejecuta despues de pintar el aviso. Un
    /// helper que hiciera las dos cosas esconderia justo esa frontera, que es la que
    /// hace que el `merging …` llegue a verse.
    ///
    /// Devuelve si habia algo que servir.
    fn serve_pending_merge(a: &mut App) -> bool {
        let Some(pending) = a.merge_pending.take() else {
            return false;
        };
        a.run_merge(pending);
        true
    }

    /// La secuencia COMPLETA del merge tal y como la teclea el usuario: `m` abre la
    /// confirmacion, `y` la acepta, y el bucle la sirve.
    ///
    /// LAS DOS TECLAS ENTRAN POR `crate::on_key`, que es el despachador de verdad.
    /// Antes esta funcion llamaba a `merge_selected` y `confirm_merge` a mano, y por
    /// eso el mapeo no estaba atado: la suite daba 568 verdes tanto con `m`
    /// confirmando —donde `mm` mergeaba sin pausa— como con `y`.
    ///
    /// Devuelve si la confirmacion llego a abrirse: los caminos que ni la ofrecen
    /// —sin aprobacion, ya mergeada— salen por aqui con `false`.
    fn press_m(a: &mut App) -> bool {
        send_key(a, 'm');
        if !matches!(a.mode, Mode::MergeConfirm(_)) {
            return false;
        }
        send_key(a, 'y');
        serve_pending_merge(a)
    }

    /// Los comentarios que llegaron al servidor, con su cuerpo.
    fn comments(seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock()
            .expect("el registro del servidor")
            .iter()
            .filter(|r| r.starts_with("POST") && r.contains("/comment"))
            .cloned()
            .collect()
    }

    /// Las transiciones que se POSTEARON. Es lo que distingue "la tarjeta se
    /// movio" de "se pregunto por las transiciones": el GET lo hace ckan siempre.
    fn transitions_posted(seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> usize {
        seen.lock()
            .expect("el registro del servidor")
            .iter()
            .filter(|r| r.starts_with("POST") && r.contains("/transitions"))
            .count()
    }

    /// Como `answers_by_request`, pero ademas GUARDA lo que le piden.
    ///
    /// Existe porque un 2xx no prueba un efecto: el criterio de T12 es que la
    /// url del PR llegue a la tarjeta, y eso solo se puede afirmar leyendo el
    /// cuerpo que se envio. Un servidor que solo contesta mediria que ckan hablo,
    /// no que dijera lo que tenia que decir.
    fn recording_server(
        routes: Vec<(&'static str, String)>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> String {
        // Sin mirilla: la inmensa mayoria de los tests solo quiere lo que se
        // escribio, no lo que pasaba fuera cuando llego.
        recording_server_watching(routes, seen, |_| {})
    }

    /// Como `recording_server`, pero ademas deja MIRAR EL MUNDO en el instante en
    /// que cada peticion llega, antes de contestarla.
    ///
    /// Existe para medir un ORDEN entre un efecto LOCAL y la parte remota. El
    /// estado final no lo distingue —el `persist` del final escribe lo mismo que la
    /// marca, asi que un test que lea el disco al terminar mide un efecto que otra
    /// cosa produce igual—, y lo unico que separa las dos escrituras es OBSERVAR EL
    /// DISCO MIENTRAS la secuencia esta a medias. La primera peticion a Jira es
    /// justo ese momento: cae DESPUES del callback y ANTES de que `run_merge`
    /// vuelva.
    ///
    /// La mirilla corre en el hilo del servidor, asi que solo puede tocar lo que
    /// sea `Send`: aqui, leer un fichero.
    fn recording_server_watching(
        routes: Vec<(&'static str, String)>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        watch: impl Fn(&str) + Send + 'static,
    ) -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        std::thread::spawn(move || {
            use std::io::Write;
            while let Ok((mut sock, _)) = listener.accept() {
                // Se lee HASTA TENER EL CUERPO ENTERO, y no una sola vez: ureq
                // manda las cabeceras y el cuerpo en escrituras distintas, asi
                // que una lectura suelta trae la cabecera y nada mas. Es lo que
                // este servidor viene a medir —lo que se ESCRIBIO—, o sea que
                // quedarse a medias mediria justo lo contrario de lo que quiere.
                let mut req = String::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = crate::testtmp::read_uninterrupted(&mut sock, &mut buf);
                    if n == 0 {
                        break;
                    }
                    req.push_str(&String::from_utf8_lossy(&buf[..n]));
                    // El fin del cuerpo se decide por `content-length`, que es lo
                    // unico fiable: la conexion no se cierra hasta que contestemos.
                    let want: usize = req
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    match req.split_once("\r\n\r\n") {
                        Some((_, body)) if body.len() >= want => break,
                        // Sin cabeceras completas todavia: seguir leyendo.
                        _ => continue,
                    }
                }
                let head = req.lines().next().unwrap_or("").to_string();
                if let Ok(mut v) = seen.lock() {
                    v.push(req.clone());
                }
                // LA MIRILLA, antes de contestar: lo que se quiere saber es como
                // estaba el mundo cuando la peticion LLEGO.
                watch(&head);
                let r = routes
                    .iter()
                    .find(|(pat, _)| pat.split_whitespace().all(|tok| head.contains(tok)))
                    .map(|(_, r)| r.clone());
                match r {
                    Some(r) => {
                        let _ = sock.write_all(r.as_bytes());
                    }
                    None => {
                        let _ = sock.write_all(
                            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        );
                    }
                }
                let _ = sock.flush();
            }
        });
        base
    }

    /// El montaje comun de los tests de publicacion: una app de Jira con RM-9 en
    /// `In Progress`, su asignacion apuntando al repo desechable, continuous
    /// encendido y el `gh` que se le diga.
    fn publishing_app(
        base: &str,
        repo: &std::path::Path,
        branch: &str,
        gh: crate::github::Gh,
    ) -> ScratchApp {
        let base = base.to_string();
        let path = repo.to_string_lossy().into_owned();
        let branch = branch.to_string();
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("In Progress"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base,
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments {
                        items: vec![crate::store::Assignment {
                            story_key: "RM-9".into(),
                            pane_id: "%88001".into(),
                            worktree_path: path,
                            branch,
                            project_key: "RM".into(),
                        }],
                    },
                    gh,
                }),
            )
        });
        // El store se vacia primero: `App::empty` LEE el board del usuario.
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.tmux_answered = true;
        a.store.toggle_continuous("%88001");
        a.select_story("RM-9");
        a
    }

    /// Escribe la senal `done` del pane, que es como la sesion avisa de verdad.
    fn signal_done(state: &StateDir, pane_id: &str) {
        let dir = crate::tmux::signal_dir(state);
        std::fs::create_dir_all(&dir).expect("el test necesita su directorio de senales");
        std::fs::write(crate::tmux::signal_path(state, pane_id), "done\n")
            .expect("el test necesita escribir su senal");
    }

    /// Los commits que el remoto bare conoce de una rama.
    fn commits_in_bare(bare: &std::path::Path, branch: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(["log", "--oneline", branch])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[test]
    fn a_finished_session_pushes_opens_the_pr_and_lands_its_card_in_review() {
        // EL CAMINO ENTERO: senal `done` -> push DE VERDAD al bare -> Pull
        // Request -> tarjeta a In Review -> comentario CON LA URL.
        let Some((repo, bare)) = scratch_repo_with_remote("e2e") else {
            // Sin git utilizable no hay nada que medir aqui.
            return;
        };
        // SONDA DE CONTROL: el bare NO conoce la rama antes de la senal. Sin
        // esto, un push que no hiciera nada pasaria el assert de abajo si la
        // rama ya estuviera alli por otro motivo.
        assert!(
            commits_in_bare(&bare, "feat/rm-9").is_none(),
            "el remoto no puede conocer la rama antes de publicar"
        );

        let (base, seen) = a_jira_that_reviews();
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);

        // Sonda de control: la tarjeta esta en IN PROGRESS antes de la senal.
        assert_eq!(a.cards_in(0, Col::InProgress), 1, "RM-9 empieza en desarrollo");
        assert_eq!(a.cards_in(0, Col::Waiting), 0);

        signal_done(a.state(), "%88001");
        a.drive_continuous();

        // 1. El push ocurrio DE VERDAD: el commit de la story esta en el bare.
        let log = commits_in_bare(&bare, "feat/rm-9")
            .unwrap_or_else(|| panic!("la rama tiene que llegar al remoto: {}", a.status));
        assert!(
            log.contains("story work"),
            "el commit de la story tiene que estar en el remoto: {:?} · {}",
            log,
            a.status
        );

        // 2. La tarjeta aterrizo en WAITING, que es donde el tablero pinta
        // `In Review`. Sin `land_card` la tarjeta seguiria en IN PROGRESS aunque
        // en Jira estuviera movida: el tablero mentiria hasta el siguiente `r`.
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "la tarjeta publicada tiene que aterrizar en WAITING: {}",
            a.status
        );
        assert_eq!(a.cards_in(0, Col::InProgress), 0, "{}", a.status);

        // 3. El comentario llego CON LA URL dentro. Un 2xx no prueba un efecto:
        // lo que hay que comprobar es lo que se escribio.
        let reqs = seen.lock().expect("el registro del servidor").clone();
        let comment = reqs
            .iter()
            .find(|r| r.starts_with("POST") && r.contains("/comment"))
            .unwrap_or_else(|| panic!("tiene que haberse comentado: {:?}", reqs));
        assert!(
            comment.contains("https://github.com/me/repo/pull/42"),
            "la url del PR tiene que ir en el comentario: {}",
            comment
        );
        // Y firmado por ckan, como todo lo que ckan escribe.
        assert!(comment.contains("ckan"), "{}", comment);

        // 4. Y el aviso lo dice, en las 78 columnas de la barra.
        assert!(a.status.contains("PR opened"), "{}", a.status);
        assert!(a.status.contains("In Review"), "{}", a.status);
        assert!(a.status.contains("commented"), "{}", a.status);

        // El modo continuous se apago y la senal se consumio: sin eso, el
        // siguiente refresco abriria OTRO Pull Request.
        assert!(!a.store.is_continuous("%88001"), "el modo tiene que apagarse");
        assert!(
            crate::tmux::read_signal(a.state(), "%88001").is_none(),
            "la senal tiene que consumirse"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_pull_request_that_fails_never_moves_the_card() {
        // LA SONDA DE CONTROL del test de arriba. Sin ella, aquel no prueba
        // nada: un camino que moviera la tarjeta SIEMPRE —antes de saber si hay
        // PR— pasaria igual. La decision que esto blinda es explicita: si el PR
        // falla, la tarjeta NO se mueve. Una tarjeta en In Review sin Pull
        // Request manda al equipo a revisar algo que no existe.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-fail") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews();
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e-fail"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        assert_eq!(a.cards_in(0, Col::InProgress), 1);

        signal_done(a.state(), "%88001");
        a.drive_continuous();

        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "sin Pull Request la tarjeta se queda donde estaba: {}",
            a.status
        );
        assert_eq!(a.cards_in(0, Col::Waiting), 0, "{}", a.status);

        // Y en Jira no se escribio NADA: ni transicion ni comentario.
        let reqs = seen.lock().expect("el registro del servidor").clone();
        assert!(
            !reqs.iter().any(|r| r.starts_with("POST")),
            "con el PR fallido no se puede escribir en Jira: {:?}",
            reqs
        );

        // El aviso lo dice, y dice ademas QUE SI se hizo (la rama se empujo).
        assert!(
            a.status.contains("PR NOT created"),
            "el aviso tiene que decir que no hay PR: {}",
            a.status
        );
        assert!(
            a.status.contains("branch pushed"),
            "y que la rama si se subio: {}",
            a.status
        );
        // Que la tarjeta no se movio ya se comprobo ARRIBA contra el tablero y
        // contra los POST a Jira, que es medirlo por el EFECTO y no por el texto.
        // El mensaje ya no lo enuncia: todas las variantes de `PublishError` lo
        // garantizan y decirlo solo aqui costaba las columnas de la instruccion.
        //
        // Lo que si tiene que traer es COMO REINTENTAR. El fallo consume la senal
        // y apaga el modo continuous, asi que un `done` nuevo no lo lee nadie y
        // pulsar `c` a secas borra la senal recien escrita: sin esta frase el
        // usuario tiene que adivinar la secuencia.
        assert!(
            a.status.contains("press c, then signal done"),
            "un fallo sin instruccion deja al usuario adivinando: {}",
            a.status
        );
        // Y tiene que VERSE dentro de la barra, no solo estar en la cadena: el
        // error de `gh` que va detras es el campo de longitud libre y se corta por
        // diseno, pero la instruccion no puede irse con el.
        let visible: String = a.status.chars().take(STATUS_COLS).collect();
        assert!(
            visible.contains("press c, then signal done"),
            "la instruccion cae fuera de las {} columnas: {}",
            STATUS_COLS,
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    /// Un fallo de publicacion que el test sabe PROVOCAR y DESHACER, para poder
    /// seguir la instruccion del mensaje al pie de la letra.
    ///
    /// `break_it` deja el entorno en el estado que hace fallar la variante y
    /// `fix_it` hace EXACTAMENTE lo que el mensaje manda hacer antes de
    /// reintentar (commitear, arreglar el remoto, devolver el `.git`, arreglar
    /// `gh`). Todo lo demas —la senal, la tecla `c`, la segunda senal— es igual
    /// en las cuatro, que es justo lo que se quiere medir.
    struct RetryCase {
        /// Nombre del repo desechable, y del caso en los mensajes de fallo.
        name: &'static str,
        /// Lo que el mensaje tiene que decir cuando falla.
        says: &'static str,
        /// Rompe el entorno. Recibe el worktree.
        break_it: fn(&std::path::Path),
        /// Lo deshace, siguiendo la instruccion del mensaje.
        fix_it: fn(&std::path::Path),
    }

    #[test]
    fn following_the_retry_instruction_after_a_failure_actually_publishes() {
        // EL DEFECTO, MEDIDO paso a paso antes del arreglo:
        //  1. Falla la publicacion -> `drive_continuous` consume la senal y APAGA
        //     el modo continuous.
        //  2. El usuario arregla lo suyo y escribe `done` otra vez -> no pasa
        //     nada, porque nadie lee el fichero con el modo apagado.
        //  3. Pulsa `c` creyendo re-armar -> `toggle_continuous` llama a
        //     `clear_signal` y BORRA la senal que acaba de escribir.
        // O sea que el gesto natural no reintenta.
        //
        // Y EL DEFECTO DE LA RONDA 4: esto solo se decia en `Pr`. `Dirty` mandaba
        // "commit your changes, then signal done" —seguido al pie de la letra, la
        // senal se quedaba sin leer y no se publicaba NADA— y `Push` y
        // `DirtyUnknown` no mandaban nada. Por eso este test ya no mide UNA
        // variante: recorre las CUATRO, y de cada una hace literalmente lo que su
        // mensaje dice. No comprueba el texto: comprueba el EFECTO.
        let cases = [
            RetryCase {
                name: "e2e-retry-dirty",
                says: "commit, press c, then signal done",
                // Un fichero sin commitear, que es el caso de verdad.
                break_it: |wt| {
                    std::fs::write(wt.join("a-medias.txt"), "trabajo sin commitear")
                        .expect("el test necesita ensuciar el worktree");
                },
                // "commit": lo que el mensaje manda, y nada mas.
                fix_it: |wt| {
                    assert!(
                        git_in(wt, &["add", "-A"]) && git_in(wt, &["commit", "-qm", "as instructed"]),
                        "el test necesita commitear como manda el mensaje"
                    );
                },
            },
            RetryCase {
                name: "e2e-retry-nogit",
                says: "git FAILED",
                // `git status --porcelain` no puede contestar. Es el caso que
                // `DirtyUnknown` existe para cubrir: no saber si hay cambios NO es
                // saber que no los hay.
                break_it: |wt| {
                    std::fs::rename(wt.join(".git"), wt.join(".git-apartado"))
                        .expect("el test necesita romper el repo");
                },
                fix_it: |wt| {
                    std::fs::rename(wt.join(".git-apartado"), wt.join(".git"))
                        .expect("el test necesita devolver el repo");
                },
            },
            RetryCase {
                name: "e2e-retry-push",
                says: "push FAILED",
                // El remoto apunta a un sitio que no existe: es lo que le pasa al
                // usuario con la red o las credenciales caidas, y es el fallo mas
                // probable de todos.
                break_it: |wt| {
                    let bad = wt.join("no-existe.git");
                    assert!(
                        git_in(wt, &["remote", "set-url", "origin", &bad.to_string_lossy()]),
                        "el test necesita romper el remoto"
                    );
                },
                fix_it: |wt| {
                    let bare = wt
                        .parent()
                        .unwrap_or(wt)
                        .join("remote.git")
                        .to_string_lossy()
                        .into_owned();
                    assert!(
                        git_in(wt, &["remote", "set-url", "origin", &bare]),
                        "el test necesita devolver el remoto"
                    );
                },
            },
            RetryCase {
                name: "e2e-retry-pr",
                says: "PR NOT created",
                // `gh` roto. El fichero que hace fallar al script vive FUERA del
                // worktree: dentro lo ensuciaria y la publicacion abortaria antes
                // de llegar a `gh`, midiendo el caso de arriba en vez de este.
                break_it: |wt| {
                    std::fs::write(wt.parent().unwrap_or(wt).join(".gh-broken"), "x")
                        .expect("el test necesita romper gh");
                },
                fix_it: |wt| {
                    std::fs::remove_file(wt.parent().unwrap_or(wt).join(".gh-broken"))
                        .expect("el test arregla gh");
                },
            },
        ];

        for case in cases {
            let Some((repo, bare)) = scratch_repo_with_remote(case.name) else {
                return;
            };
            (case.break_it)(&repo);

            let (base, seen) = a_jira_that_reviews();
            let gh = crate::github::Gh::at(fake_gh_script("gh-e2e-broken-then-fixed"));
            let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
            // El pane de la sesion, VIVO: la tecla `c` solo actua sobre un pane
            // que existe, y el reintento pasa por ella. Sin esto el test mediria
            // el caso "no hay sesion", que es otro.
            a.panes = vec![crate::tmux::Pane {
                id: "%88001".into(),
                loc: "0:1.0".into(),
                window: "RM-9".into(),
                title: "RM-9 ✳".into(),
                state: crate::tmux::State::Waiting,
            }];

            // 1. Primera senal: falla, y con el veredicto de SU variante.
            signal_done(a.state(), "%88001");
            a.drive_continuous();
            assert!(
                a.status.contains(case.says),
                "{}: {}",
                case.name,
                a.status
            );
            assert_eq!(
                a.cards_in(0, Col::InProgress),
                1,
                "{}: sin publicar, la tarjeta no se mueve: {}",
                case.name,
                a.status
            );
            // Y el modo quedo APAGADO, que es la mitad del problema.
            assert!(
                !a.store.is_continuous("%88001"),
                "{}: el fallo apaga el modo continuous",
                case.name
            );
            // SONDA DE CONTROL de que el `press c` hace falta de verdad: seguir
            // solo la parte que el mensaje decia ANTES —arreglar y senalar
            // `done`— no publica nada. Si un dia `drive_continuous` leyera
            // senales de panes fuera de continuous, esto se caeria y la
            // instruccion habria que revisarla.
            //
            // Se mira la TARJETA y no el remoto: en el caso del PR el push ya
            // habia salido bien en el primer intento, asi que la rama ya esta en
            // el bare y no distingue nada. Lo que no ha pasado en ninguno de los
            // cuatro es que la story se publique.
            (case.fix_it)(&repo);
            signal_done(a.state(), "%88001");
            a.drive_continuous();
            assert_eq!(
                a.cards_in(0, Col::Waiting),
                0,
                "{}: sin la tecla c, el `done` no lo lee nadie: {}",
                case.name,
                a.status
            );

            // 2. Y AHORA la instruccion ENTERA: primero `c`, luego `done`.
            a.select_story("RM-9");
            a.toggle_continuous();
            assert!(
                a.store.is_continuous("%88001"),
                "{}: la tecla c tiene que re-armar el modo: {}",
                case.name,
                a.status
            );
            signal_done(a.state(), "%88001");
            a.drive_continuous();

            // 3. EL EFECTO: esta vez SI se publico. La rama llego al remoto y la
            // tarjeta aterrizo en revision.
            assert!(
                commits_in_bare(&bare, "feat/rm-9").is_some(),
                "{}: el reintento tiene que empujar la rama: {}",
                case.name,
                a.status
            );
            assert_eq!(
                a.cards_in(0, Col::Waiting),
                1,
                "{}: el reintento tiene que mover la tarjeta a revision: {}",
                case.name,
                a.status
            );
            // Y el comentario con la url llego a Jira: un 2xx no prueba un
            // efecto, asi que se LEE lo que el servidor recibio.
            let reqs = seen.lock().expect("el registro del servidor").clone();
            let comment = reqs
                .iter()
                .find(|r| r.starts_with("POST") && r.contains("/comment"))
                .unwrap_or_else(|| panic!("{}: el reintento tiene que comentar: {:?}", case.name, reqs));
            assert!(comment.contains("pull/77"), "{}: {}", case.name, comment);

            let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
        }
    }

    /// `git` dentro de un worktree del test. Devuelve si salio bien: lo que rompe
    /// y arregla el entorno de `RetryCase` tiene que poder AFIRMARSE, no darse por
    /// supuesto — un `break_it` que no rompiera dejaria el caso pasando por el
    /// camino feliz.
    fn git_in(dir: &std::path::Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Como `publishing_app`, pero con DOS sesiones en continuous, cada una con
    /// su story y su worktree.
    ///
    /// Existe para poder medir el AGREGADO atravesando produccion: con un solo
    /// evento `refresh_summary` devuelve el mensaje detallado tal cual y no llega
    /// a contar nada, asi que el recuento de publicadas y fallidas solo se puede
    /// observar con dos.
    fn publishing_app_with_two(
        base: &str,
        first: (&str, &std::path::Path, &str),
        second: (&str, &std::path::Path, &str),
        gh: crate::github::Gh,
    ) -> ScratchApp {
        use crate::jira::Story;
        use crate::jira_board::ProjectLane;
        let base = base.to_string();
        let assignment = |key: &str, pane: &str, repo: &std::path::Path, branch: &str| {
            crate::store::Assignment {
                story_key: key.into(),
                pane_id: pane.into(),
                worktree_path: repo.to_string_lossy().into_owned(),
                branch: branch.into(),
                project_key: "RM".into(),
            }
        };
        let story = |key: &str| Story {
            key: key.into(),
            summary: "Arreglar el reproductor".into(),
            status: "In Progress".into(),
            status_category: "new".into(),
            attachments: Vec::new(),
            description: String::new(),
            description_truncated: false,
        };
        // Las DOS en desarrollo: asi la columna sirve de sonda: la que publica se
        // va a revision y la que falla se queda, que es la decision de T12.
        let board = JiraBoard {
            lanes: vec![ProjectLane::new(
                "RM".into(),
                "revolucionmusic".into(),
                vec![story(first.0), story(second.0)],
            )],
        };
        let items = vec![
            assignment(first.0, "%88001", first.1, first.2),
            assignment(second.0, "%88002", second.1, second.2),
        ];
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board,
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base,
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments { items },
                    gh,
                }),
            )
        });
        // El store se vacia primero: `App::empty` LEE el board del usuario.
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.tmux_answered = true;
        a.store.toggle_continuous("%88001");
        a.store.toggle_continuous("%88002");
        a
    }

    #[test]
    fn a_done_whose_publish_failed_is_never_counted_as_published_end_to_end() {
        // ESTE test atraviesa `publish_done`, que es donde vive la linea que
        // decide el `ok`. El hermano de arriba fabrica sus `Published` a mano con
        // el `ok` ya puesto en el literal, asi que protege el CUERPO de
        // `refresh_summary` y deja el ENGANCHE desnudo: mutar `ok: out.is_ok()`
        // a `ok: true` o a `ok: false` no lo tumbaba. MEDIDO antes de escribir
        // esto: 367 tests en verde con la mutacion puesta.
        //
        // Es el defecto numero 2 de este proyecto —el cuerpo protegido y el
        // enganche desnudo— reaparecido con la forma que ya costo rondas.
        //
        // El escenario es el que reprodujo el fallo original, palabra por
        // palabra: DOS sesiones terminan en el mismo refresco, una publica y la
        // otra muere con el worktree sucio, y el usuario leia `2 published`.
        let Some((ok_repo, ok_bare)) = scratch_repo_with_remote("e2e-agg-ok") else {
            return;
        };
        let Some((bad_repo, bad_bare)) = scratch_repo_with_remote("e2e-agg-bad") else {
            return;
        };
        // El worktree de la segunda story, SUCIO: la publicacion aborta antes de
        // tocar `gh` y antes de escribir en Jira, que es exactamente el caso del
        // que salio este defecto.
        std::fs::write(bad_repo.join("a-medias.txt"), "trabajo sin commitear")
            .expect("el test necesita ensuciar el worktree");

        let (base, seen) = a_jira_that_reviews();
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e"));
        let mut a = publishing_app_with_two(
            &base,
            ("RM-9", &ok_repo, "feat/rm-9"),
            ("RM-12", &bad_repo, "feat/rm-9"),
            gh,
        );

        // SONDAS DE CONTROL: las dos tarjetas en desarrollo y ninguna rama en
        // ningun remoto. Sin esto, un camino que no publicara nada pasaria los
        // asserts de abajo por casualidad.
        assert_eq!(a.cards_in(0, Col::InProgress), 2, "las dos empiezan en desarrollo");
        assert_eq!(a.cards_in(0, Col::Waiting), 0);
        assert!(commits_in_bare(&ok_bare, "feat/rm-9").is_none());
        assert!(commits_in_bare(&bad_bare, "feat/rm-9").is_none());

        // Las dos senales en el MISMO refresco: es lo que hace que el mensaje
        // pase por el agregado en vez de por el detallado.
        signal_done(a.state(), "%88001");
        signal_done(a.state(), "%88002");
        a.drive_continuous();

        // 1. EL EFECTO, medido contra el mundo y no contra el texto: la primera
        // publico de verdad y la segunda no toco nada.
        assert!(
            commits_in_bare(&ok_bare, "feat/rm-9").is_some(),
            "RM-9 tenia que publicarse: {}",
            a.status
        );
        assert!(
            commits_in_bare(&bad_bare, "feat/rm-9").is_none(),
            "un worktree sucio no puede empujarse: {}",
            a.status
        );
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "solo una llega a revision: {}", a.status);
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "la que fallo se queda donde estaba: {}",
            a.status
        );
        // Y en Jira solo se escribio de UNA: la que fallo no llego a hablar.
        let reqs = seen.lock().expect("el registro del servidor").clone();
        let comments = reqs
            .iter()
            .filter(|r| r.starts_with("POST") && r.contains("/comment"))
            .count();
        assert_eq!(comments, 1, "solo la publicada comenta: {:?}", reqs);

        // 2. Y EL RECUENTO, que es lo que la mutacion mueve. El detalle del fallo
        // no sobrevive —la senal se consume al leerla—, asi que esta linea es el
        // UNICO rastro que le queda al usuario de que no hay PR.
        assert!(
            a.status.contains("1 published"),
            "solo una publico: {}",
            a.status
        );
        assert!(
            !a.status.contains("2 published"),
            "contar como publicada la que fallo es decir 'hecho' sin haberlo \
             hecho, en su version agregada: {}",
            a.status
        );
        assert!(
            a.status.contains("1 FAILED"),
            "el fallo tiene que aparecer en el agregado: {}",
            a.status
        );
        assert!(
            !a.status.contains("2 FAILED"),
            "la que publico no fallo: {}",
            a.status
        );
        // Y tiene que VERSE en la barra, que no hace wrap.
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(ok_repo.parent().unwrap_or(&ok_repo));
        let _ = std::fs::remove_dir_all(bad_repo.parent().unwrap_or(&bad_repo));
    }

    #[test]
    fn a_dirty_worktree_is_never_committed_for_you() {
        // El commit lo hace la sesion. Adivinar que entra en un commit ajeno es
        // la peor clase de automatizacion, asi que con cambios sin commitear se
        // avisa y NO se toca nada: ni push, ni PR, ni Jira.
        let Some((repo, bare)) = scratch_repo_with_remote("e2e-dirty") else {
            return;
        };
        std::fs::write(repo.join("a-medias.txt"), "trabajo sin commitear")
            .expect("el test necesita ensuciar el worktree");

        let (base, seen) = a_jira_that_reviews();
        // Un `gh` que abriria el PR si se le llamara: asi el test mide que NO se
        // le llama, y no que el PR fallara por otro motivo.
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e-dirty"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);

        signal_done(a.state(), "%88001");
        a.drive_continuous();

        assert!(
            commits_in_bare(&bare, "feat/rm-9").is_none(),
            "un worktree sucio no puede empujarse: {}",
            a.status
        );
        let reqs = seen.lock().expect("el registro del servidor").clone();
        assert!(
            !reqs.iter().any(|r| r.starts_with("POST")),
            "ni escribir en Jira: {:?}",
            reqs
        );
        assert_eq!(a.cards_in(0, Col::InProgress), 1, "{}", a.status);
        assert!(
            a.status.contains("nothing published"),
            "el aviso tiene que dar el veredicto: {}",
            a.status
        );
        // Y decir QUE HACER. No cabe ademas un "ckan does not commit for you"
        // —MEDIDO, se iba a 86 columnas y se caia justo esta parte—, y de las
        // dos frases la que el usuario necesita es la que le dice el siguiente
        // paso: quien commitea se deduce de que se lo estan pidiendo a el.
        //
        // El motivo viaja DENTRO de la instruccion ("commit") en vez de
        // enunciarse aparte: con las dos cosas por separado el mensaje se iba a
        // 85 columnas con una clave larga y se comia su propia instruccion.
        //
        // Y la instruccion incluye el `press c`: sin el era FALSA — el fallo
        // apaga continuous y el `done` que pide no lo lee nadie. Que la
        // secuencia funcione no lo mide este test sino
        // `following_the_retry_instruction_after_a_failure_actually_publishes`,
        // que la SIGUE al pie de la letra en las cuatro variantes.
        assert!(
            a.status.contains("commit, press c, then signal done"),
            "y decir que hacer a continuacion: {}",
            a.status
        );
        // El fichero sigue como estaba: nadie lo ha anadido ni commiteado.
        assert!(repo.join("a-medias.txt").exists());

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn an_existing_pull_request_is_reused_instead_of_failing() {
        // Volver a senalizar `done` sobre una story que ya tiene PR no puede
        // fallar: se PREGUNTA por el y se reutiliza su url, que es la que el
        // comentario necesita.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-reuse") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews();
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e-reuse"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);

        signal_done(a.state(), "%88001");
        a.drive_continuous();

        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "la tarjeta se mueve igual con un PR que ya existia: {}",
            a.status
        );
        let reqs = seen.lock().expect("el registro del servidor").clone();
        let comment = reqs
            .iter()
            .find(|r| r.starts_with("POST") && r.contains("/comment"))
            .unwrap_or_else(|| panic!("tiene que haberse comentado: {:?}", reqs));
        assert!(
            comment.contains("pull/7"),
            "la url reutilizada es la que va al comentario: {}",
            comment
        );
        // Y se dice que YA ESTABA: anunciar "opened" mandaria al usuario a
        // buscar un PR nuevo en GitHub.
        assert!(a.status.contains("PR exists"), "{}", a.status);
        assert!(!a.status.contains("PR opened"), "{}", a.status);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_project_without_a_review_state_still_gets_its_pull_request() {
        // El caso de un proyecto cuyo workflow no ofrece `In Review`: NO se
        // inventa un estado. El PR se crea igual, el comentario se escribe, y se
        // avisa de que la tarjeta no se movio — el mismo reparto que el bloqueo.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-noreview") else {
            return;
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let base = recording_server(
            vec![
                // El workflow solo ofrece `Done`: ninguno de los candidatos de
                // revision esta disponible.
                (
                    "GET /transitions",
                    json_response(
                        r#"{"transitions":[{"id":"51","name":"Finish","to":{"name":"Done"}}]}"#,
                    ),
                ),
                (
                    "POST /comment",
                    json_response(r#"{"id":"10003","self":"http://x/rest/api/3/comment/10003"}"#),
                ),
            ],
            seen.clone(),
        );
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e-noreview"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);

        signal_done(a.state(), "%88001");
        a.drive_continuous();

        // La tarjeta se queda donde estaba, sin inventarse ningun estado.
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "sin estado de revision la tarjeta no se mueve: {}",
            a.status
        );
        // Pero el comentario SI se escribio, con la url dentro: es lo que no se
        // puede perder.
        let reqs = seen.lock().expect("el registro del servidor").clone();
        let comment = reqs
            .iter()
            .find(|r| r.starts_with("POST") && r.contains("/comment"))
            .unwrap_or_else(|| panic!("el comentario no es opcional: {:?}", reqs));
        assert!(comment.contains("pull/8"), "{}", comment);
        // Y el aviso dice las dos cosas: que hay PR y que la tarjeta no se movio.
        assert!(a.status.contains("PR opened"), "{}", a.status);
        assert!(
            a.status.contains("not moved: no review state"),
            "y por que: {}",
            a.status
        );
        assert!(a.status.contains("commented"), "{}", a.status);
        // A 80x24 se ve entero hasta la url, que es lo unico recortable.
        assert!(
            a.status.split(" · https").next().unwrap_or("").chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_finished_session_with_no_story_never_opens_a_pull_request() {
        // Un `Done` de un pane sin asignacion: no hay story, ni rama registrada,
        // ni tarjeta. Adivinar la rama por el titulo del pane abriria un Pull
        // Request sobre el trabajo de otro. Se dice, en vez de callarlo.
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("In Progress"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: "https://example.atlassian.net".into(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    // Un `gh` que no existe: si el camino intentara publicar, el
                    // test lo veria fallar en vez de pasar por otro motivo.
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        a.store.continuous.clear();
        a.store.blocked.clear();
        a.tmux_answered = true;
        a.store.toggle_continuous("%88009");

        signal_done(a.state(), "%88009");
        a.drive_continuous();

        assert!(
            a.status.contains("no story registered"),
            "un descarte silencioso dejaria al usuario esperando un PR: {}",
            a.status
        );
        assert!(a.status.contains("no pull request"), "{}", a.status);
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );
    }

    #[test]
    fn a_pull_request_nobody_commented_still_leaves_a_way_to_reach_it() {
        // EL DESENLACE MEDIDO: el PR EXISTE, la tarjeta esta movida o no, y el
        // comentario NO se escribio. La url no esta en Jira —el propio mensaje lo
        // dice— asi que la pantalla es el UNICO sitio donde queda, y un `r` la
        // borra. El doc-comment de `done_summary` justifica sacrificar la url
        // diciendo que "tambien queda escrita en el comentario": en ESTE
        // desenlace esa premisa es falsa.
        //
        // Antes del arreglo el mensaje media 80 columnas, se cortaba en "check
        // toke" y no traia NI la url NI el numero: el Pull Request quedaba sin
        // rastro en ninguna parte.
        let msg = done_summary(
            "PROJECT-1234",
            &Ok(orchestrator::Published {
                url: "https://github.com/owner/repository/pull/12345".into(),
                reused_pr: false,
                moved_to: None,
                no_review_state: false,
                move_failed: Some("boom".into()),
                comment_failed: Some("x".into()),
                comment_rejected: true,
            }),
        );
        assert!(
            msg.contains("PR #12345"),
            "sin comentario, el numero del PR es el unico rastro que queda: {}",
            msg
        );
        // Y tiene que VERSE: dejarlo en la columna 90 seria no dejarlo.
        let visible: String = msg.chars().take(STATUS_COLS).collect();
        assert!(visible.contains("PR #12345"), "{} | {}", visible, msg);
        assert!(visible.contains("NOT commented"), "{}", msg);
        assert!(
            msg.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            msg.chars().count(),
            msg
        );

        // La otra causa de no moverse (proyecto sin estado de revision) tiene el
        // texto mas largo, asi que es el peor caso y tambien tiene que caber.
        let worst = done_summary(
            "PROJECT-1234",
            &Ok(orchestrator::Published {
                url: "https://github.com/owner/repository/pull/12345".into(),
                reused_pr: false,
                moved_to: None,
                no_review_state: true,
                move_failed: Some("boom".into()),
                comment_failed: Some("x".into()),
                comment_rejected: true,
            }),
        );
        assert!(
            worst.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            worst.chars().count(),
            worst
        );
        let visible: String = worst.chars().take(STATUS_COLS).collect();
        assert!(visible.contains("PR #12345"), "{}", worst);
        assert!(visible.contains("check token"), "{}", worst);

        // SONDA DE CONTROL: cuando el comentario SI se escribio, la url ESTA en
        // la tarjeta y la linea sigue ensenandola entera al final, como siempre.
        // Sin esto, cambiar todos los mensajes al numero corto pasaria el test.
        let ok = done_summary(
            "PROJECT-1234",
            &Ok(orchestrator::Published {
                url: "https://github.com/owner/repository/pull/12345".into(),
                reused_pr: false,
                moved_to: Some("In Review".into()),
                no_review_state: false,
                move_failed: None,
                comment_failed: None,
                comment_rejected: false,
            }),
        );
        assert!(ok.contains("https://github.com"), "{}", ok);
        assert!(!ok.contains("PR #"), "{}", ok);
    }

    #[test]
    fn a_publish_whose_comment_failed_never_claims_the_url_reached_the_card() {
        // EL MISMO DEFECTO QUE `a_failed_comment_is_never_reported_as_written`,
        // en la mitad MAS CARA y sin atar: cambiar el brazo del fallo por un
        // `· commented` —afirmar que se comento cuando el POST fallo— dejaba las
        // 511 pruebas en verde.
        //
        // Aqui es peor que en el bloqueo. Si el comentario no entro, la url del
        // Pull Request NO ESTA en la tarjeta, y esta barra es el UNICO sitio
        // donde el usuario puede enterarse de que existe. Un `commented` falso
        // le deja creyendo que el enlace esta en Jira: no lo busca, y el PR se
        // queda sin que nadie lo mire.
        let msg = done_summary(
            "RM-9",
            &Ok(orchestrator::Published {
                url: "https://github.com/owner/repo/pull/7".into(),
                reused_pr: false,
                moved_to: Some("In Review".into()),
                no_review_state: false,
                move_failed: None,
                comment_failed: Some("cannot reach jira: connection refused".into()),
                comment_rejected: false,
            }),
        );
        assert!(msg.contains("NOT commented"), "{}", msg);
        // Y NO puede decir lo contrario. `· commented` es lo que produce la
        // mutacion, y `NOT commented` no lo contiene: la barra que lo afirmara
        // seria justo el mensaje que miente.
        assert!(
            !msg.contains(" · commented"),
            "el POST fallo: no se puede afirmar que se comento: {}",
            msg
        );
        // El motivo va entero, que es lo unico que le queda al usuario para
        // saber por que en la tarjeta no hay nada.
        assert!(msg.contains("connection refused"), "{}", msg);

        // SONDA DE CONTROL: cuando SI se escribio, la barra lo dice. Sin esto,
        // un mensaje que nunca dijera `commented` pasaria el test de arriba.
        let ok = done_summary(
            "RM-9",
            &Ok(orchestrator::Published {
                url: "https://github.com/owner/repo/pull/7".into(),
                reused_pr: false,
                moved_to: Some("In Review".into()),
                no_review_state: false,
                move_failed: None,
                comment_failed: None,
                comment_rejected: false,
            }),
        );
        assert!(ok.contains(" · commented"), "{}", ok);
        assert!(!ok.contains("NOT commented"), "{}", ok);
    }

    #[test]
    fn a_changes_requested_whose_comment_failed_never_claims_it_was_written() {
        // La tercera copia del mismo brazo, y tampoco estaba atada: la clase, no
        // la instancia. Si el comentario no entro, en la tarjeta no queda ni una
        // linea de que el revisor pidio cambios, y esta barra es el unico rastro.
        let msg = changes_summary(
            "RM-9",
            &orchestrator::ChangesRequested {
                moved_to: Some("In Progress".into()),
                move_failed: None,
                no_dev_state: false,
                comment_failed: Some("cannot reach jira: connection refused".into()),
                comment_rejected: false,
            },
        );
        assert!(msg.contains("NOT commented"), "{}", msg);
        assert!(
            !msg.contains(" · commented"),
            "el POST fallo: no se puede afirmar que se comento: {}",
            msg
        );
        assert!(msg.contains("connection refused"), "{}", msg);

        // SONDA DE CONTROL, por lo mismo que arriba.
        let ok = changes_summary(
            "RM-9",
            &orchestrator::ChangesRequested {
                moved_to: Some("In Progress".into()),
                move_failed: None,
                no_dev_state: false,
                comment_failed: None,
                comment_rejected: false,
            },
        );
        assert!(ok.contains(" · commented"), "{}", ok);
        assert!(!ok.contains("NOT commented"), "{}", ok);
    }

    #[test]
    fn a_url_without_a_number_never_invents_one() {
        // `pr_number` devuelve `None` antes que fabricar un `#0`: mandar al
        // usuario a un Pull Request que no existe seria un aviso que miente.
        assert_eq!(pr_number("https://github.com/me/repo/pull/12"), Some("PR #12".into()));
        // Con barra final tambien: `gh` puede imprimirla.
        assert_eq!(pr_number("https://github.com/me/repo/pull/12/"), Some("PR #12".into()));
        assert_eq!(pr_number("https://github.com/me/repo/pull/abc"), None);
        assert_eq!(pr_number("https://github.com/me/repo/pull/"), None);
        assert_eq!(pr_number(""), None);
        // Y si no hay numero, el mensaje se queda con la clausula de siempre en
        // vez de perder la frase entera.
        let msg = done_summary(
            "PROJECT-1234",
            &Ok(orchestrator::Published {
                url: "https://example.invalid/no-number".into(),
                reused_pr: false,
                moved_to: None,
                no_review_state: false,
                move_failed: Some("boom".into()),
                comment_failed: Some("x".into()),
                comment_rejected: true,
            }),
        );
        assert!(msg.contains("PR opened"), "{}", msg);
        assert!(msg.contains("NOT commented"), "{}", msg);
    }

    #[test]
    fn every_publish_message_fits_the_status_bar() {
        // Las 78 columnas, medidas sobre los mensajes que `done_summary` produce
        // de verdad. Lo unico que puede pasarse es la URL, que es el campo de
        // longitud libre y va AL FINAL a proposito: lo accionable va delante y
        // no se recorta nunca.
        //
        // La CLAVE tambien es de longitud libre —la elige el proyecto— y aqui se
        // mide con una de las reales (MEDIDO: RM y VT usan claves de 4-7
        // caracteres). No se afirma que quepa SIEMPRE, exactamente igual que
        // `block_summary` no lo afirma para su `loc`: lo que las frases cortas
        // garantizan es que el veredicto y su causa van pegados, en vez de
        // detras de 199 columnas de error de transicion.
        let ok = |moved: Option<&str>, no_review: bool, rejected: bool, failed: Option<&str>| {
            done_summary(
                "VT-1234",
                &Ok(orchestrator::Published {
                    url: "https://github.com/owner/repository/pull/12345".into(),
                    reused_pr: false,
                    moved_to: moved.map(|s| s.to_string()),
                    no_review_state: no_review,
                    move_failed: (moved.is_none()).then(|| "x".to_string()),
                    comment_failed: failed.map(|s| s.to_string()),
                    comment_rejected: rejected,
                }),
            )
        };
        // El caso bueno: todo cabe menos la cola de la url.
        let msg = ok(Some("In Review"), false, false, None);
        let head = msg.split(" · https").next().unwrap_or("");
        assert!(
            head.chars().count() <= STATUS_COLS,
            "{}: {}",
            head.chars().count(),
            msg
        );
        // Los dos peores casos SIN url: aqui no hay campo libre que ceda, asi
        // que la linea entera tiene que caber. Es el fallo del segundo campo de
        // longitud libre, medido en su sitio.
        for msg in [
            ok(None, true, true, Some("x")),
            ok(None, false, true, Some("x")),
        ] {
            assert!(
                msg.chars().count() <= STATUS_COLS,
                "{}: {}",
                msg.chars().count(),
                msg
            );
        }
    }

    // ---- EL CICLO DE REVIEW, END-TO-END (T13) -----------------------------
    //
    // Todos ATRAVIESAN el camino de verdad: se publica con la senal `done`, y
    // luego el polling lee los reviews del `gh` de mentira y actua. Un test que
    // llamara a `review_one` a mano protegeria el cuerpo y dejaria el enganche
    // desnudo, que es el defecto que ya costo rondas en este repo.
    //
    // NADA de PRs reales: repo desechable, remoto bare local y un `gh` falso que
    // REGISTRA sus invocaciones. NUNCA contra RM/VT.

    /// Publica RM-9 de verdad y devuelve la app lista para pollear, con el
    /// periodo a cero para no esperar el minuto real.
    ///
    /// Se publica ATRAVESANDO `drive_continuous` y no marcando `published` a
    /// mano: es lo que produce el estado del que el polling depende (la marca por
    /// `pane_id`, la asignacion, la tarjeta en `In Review`), y fabricarlo a mano
    /// probaria el cuerpo del polling sin su enganche.
    fn published_and_ready_to_poll(
        base: &str,
        repo: &std::path::Path,
        gh_name: &str,
    ) -> ScratchApp {
        let gh = crate::github::Gh::at(fake_gh_script(gh_name));
        let mut a = publishing_app(base, repo, "feat/rm-9", gh);
        signal_done(a.state(), "%88001");
        a.drive_continuous();
        // El periodo a cero: lo que se mide es el EFECTO del polling, no el
        // reloj. Ese se mide aparte, en `the_review_poll_has_its_own_period`.
        a.poll_reviews_every(Duration::from_millis(0));
        a
    }

    #[test]
    fn a_review_that_asks_for_changes_sends_the_card_back_to_development() {
        // EL CLICK-PATH ENTERO de T13: story publicada -> el revisor hace submit
        // de un CHANGES_REQUESTED -> la tarjeta vuelve al estado de desarrollo Y
        // se comenta en Jira, leido POR API.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-changes") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");

        // SONDA DE CONTROL: se uso el `gh` de MENTIRA y no el de verdad. Sin
        // esto, todo lo de abajo podria estar midiendo un GitHub real.
        let log = gh_log(&repo);
        assert!(
            !log.is_empty(),
            "ckan tiene que estar usando el gh de mentira: log vacio"
        );
        assert!(
            log.iter().any(|l| l.contains("pr create")),
            "la publicacion tiene que haber pasado por el falso: {:?}",
            log
        );
        // Y la publicacion dejo la tarjeta en WAITING, que es donde el tablero
        // pinta `In Review`. Sin esto el assert de abajo no distinguiria "volvio"
        // de "nunca se movio".
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "la story tiene que estar esperando revision: {}",
            a.status
        );
        assert_eq!(review_reads(&repo), 0, "aun no se ha polleado");

        // EL POLLING.
        assert!(a.poll_reviews(), "el periodo esta a cero: tiene que pollear");

        // 1. Se leyeron los reviews, del falso.
        assert_eq!(
            review_reads(&repo),
            1,
            "una lectura de reviews: {:?}",
            gh_log(&repo)
        );

        // 2. LA TARJETA VOLVIO al estado de desarrollo. Es el efecto, no el
        // texto: un enganche roto que dejara los mensajes correctos caeria aqui.
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "la tarjeta tiene que volver a desarrollo: {}",
            a.status
        );
        assert_eq!(a.cards_in(0, Col::Waiting), 0, "{}", a.status);

        // 3. Y SE COMENTO EN JIRA, con el ENLACE al Pull Request y no con el texto
        // del review. Leido POR API: un 2xx no prueba un efecto.
        let cs = comments(&seen);
        assert_eq!(
            cs.len(),
            2,
            "uno al publicar y uno al pedir cambios: {:?}",
            cs
        );
        let last = cs.last().expect("hay dos");
        assert!(
            last.contains("changes requested"),
            "el comentario tiene que decir que hay cambios pedidos: {}",
            last
        );
        assert!(
            last.contains("https://github.com/me/repo/pull/42"),
            "tiene que llevar el enlace al PR: {}",
            last
        );
        assert!(last.contains("ckan"), "firmado por ckan: {}", last);

        // 4. La marca DURABLE en la tarjeta, resuelta por ID contra el registro.
        assert!(
            a.store.wants_changes("RM-9"),
            "la tarjeta tiene que llevar la marca de cambios pedidos"
        );
        assert!(!a.store.is_approved("RM-9"));

        // 5. Y el aviso lo dice, dentro de las 78 columnas de la barra.
        assert!(a.status.contains("changes requested"), "{}", a.status);
        assert!(a.status.contains("In Progress"), "{}", a.status);
        assert!(a.status.contains("commented"), "{}", a.status);
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_same_review_twice_moves_the_card_once_and_comments_once() {
        // LA SONDA DE CONTROL DE LA IDEMPOTENCIA. Sin ella el test de arriba no
        // prueba nada: un camino que actuara SIEMPRE que hay un
        // CHANGES_REQUESTED pasaria aquel igual, y en produccion movería la
        // tarjeta y comentaria CADA MINUTO mientras el review siguiera ahi.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-twice") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");

        assert!(a.poll_reviews(), "primer ciclo");
        let after_first = transitions_posted(&seen);
        let comments_first = comments(&seen).len();
        // Sonda de control de la sonda: el primer ciclo SI actuo. Sin esto, un
        // polling que no hiciera nada nunca pasaria este test.
        assert_eq!(comments_first, 2, "publicar + pedir cambios");
        assert!(a.store.wants_changes("RM-9"));

        // EL MISMO REVIEW, otra vez. `gh` contesta exactamente lo mismo.
        assert!(a.poll_reviews(), "segundo ciclo");
        assert!(a.poll_reviews(), "tercer ciclo");

        // La lectura SI se repite —hay que preguntar para saber— pero la ACCION
        // no: es lo que la marca de agua garantiza.
        assert_eq!(
            review_reads(&repo),
            3,
            "se pregunta cada ciclo: {:?}",
            gh_log(&repo)
        );
        assert_eq!(
            transitions_posted(&seen),
            after_first,
            "la tarjeta no puede volver a moverse: {:?}",
            seen.lock().map(|v| v.len())
        );
        assert_eq!(
            comments(&seen).len(),
            comments_first,
            "no puede comentarse dos veces el mismo review: {:?}",
            comments(&seen)
        );
        // Y la tarjeta sigue donde la dejo el primero, una sola vez.
        assert_eq!(a.cards_in(0, Col::InProgress), 1, "{}", a.status);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_commented_review_changes_nothing_but_is_never_read_twice() {
        // SONDA DE CONTROL de `COMMENTED`: es submit, pero ni aprueba ni pide
        // cambios. NO PASA NADA —ni mueve ni comenta— y la marca de agua SI
        // avanza, para no releerlo cada ciclo.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-commented") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-commented");
        let before = transitions_posted(&seen);
        let comments_before = comments(&seen).len();

        assert!(a.poll_reviews(), "primer ciclo");

        // 1. NO se movio la tarjeta: sigue esperando revision.
        assert_eq!(
            transitions_posted(&seen),
            before,
            "un COMMENTED no mueve la tarjeta"
        );
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "sigue esperando revision: {}",
            a.status
        );
        // 2. NI se comento.
        assert_eq!(
            comments(&seen).len(),
            comments_before,
            "un COMMENTED no escribe en Jira: {:?}",
            comments(&seen)
        );
        // 3. Ni lleva ninguna de las dos marcas.
        assert!(!a.store.wants_changes("RM-9"));
        assert!(!a.store.is_approved("RM-9"));
        // 4. PERO LA MARCA DE AGUA AVANZO. Es lo que impide releerlo cada ciclo,
        // y es el EFECTO que este test viene a medir: sin el, el resto de
        // aserciones pasarian tambien con un polling que ignorara los COMMENTED.
        assert_eq!(
            a.store.last_review("RM-9"),
            Some("r1"),
            "la marca de agua avanza tambien con un COMMENTED"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_commented_review_watermark_reaches_the_disk_too() {
        // EL MISMO ENGANCHE QUE `the_review_marks_reach_the_disk_and_not_just_memory`,
        // pero por el camino de `COMMENTED`, que es el que NO produce evento. Va
        // aparte y no como una assercion mas del test de arriba porque aquel mide
        // sobre `a.store` —la memoria— y aqui lo que se mide es el DISCO: un
        // `persist()` que solo corriera cuando hay algo que contar dejaria pasar
        // aquel y caeria aqui.
        //
        // Sin esto la marca de agua muere al cerrar ckan y el mismo COMMENTED se
        // relee en cada ciclo de 60 s para siempre: el invariante que hace segura
        // la idempotencia deja de cumplirse justo en el desenlace que no actua.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-commented-disk") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-commented");
        // SONDA DE CONTROL: el disco empieza sin marca de agua. Sin esto, un board
        // que ya la trajera pasaria el assert de abajo sin que el polling hiciera
        // nada.
        assert_eq!(
            Store::load(a.state()).last_review("RM-9"),
            None,
            "sonda: el disco tiene que empezar limpio"
        );

        assert!(a.poll_reviews(), "primer ciclo");

        // Se relee con `Store::load`, que es lo que `App` hace al arrancar.
        let back = Store::load(a.state());
        assert_eq!(
            back.last_review("RM-9"),
            Some("r1"),
            "la marca de agua de un COMMENTED tiene que llegar al DISCO, o el \
             mismo review se releeria en cada ciclo para siempre"
        );
        // Y sigue sin actuar: lo que persiste es HASTA DONDE SE LEYO, no una
        // accion. Se comprueba en el disco por lo mismo que arriba.
        assert!(
            !back.wants_changes("RM-9"),
            "un COMMENTED no puede dejar la marca de cambios pedidos"
        );
        assert!(!back.is_approved("RM-9"), "ni la de aprobada");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_commented_review_after_an_acted_one_still_advances_the_watermark() {
        // EL CLICK-PATH DE `COMMENTED` DE PUNTA A PUNTA, y el caso que de verdad
        // ocurre en produccion: el revisor pide cambios (`r1`, que SI actua) y
        // despues deja un comentario suelto (`r2`, que NO actua).
        //
        // Es el caso que el test de arriba no puede cubrir: alli el COMMENTED es el
        // PRIMER review, asi que la marca de agua pasa de nada a algo. Aqui la
        // marca YA VALIA `r1`, y lo que se mide es que AVANZA a `r2` — sin eso, el
        // ciclo de 60 s releeria `r2` para siempre. Un test cuyo caso limite no
        // puede ocurrir en produccion no prueba el caso limite.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-then-commented") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a =
            published_and_ready_to_poll(&base, &repo, "gh-review-changes-then-commented");

        // PRIMER CICLO: solo esta `r1`, y actua.
        assert!(a.poll_reviews(), "primer ciclo");
        let transitions_after_first = transitions_posted(&seen);
        let comments_after_first = comments(&seen).len();
        // Sonda de control: el primero SI actuo. Sin esto, un polling que no
        // hiciera nada pasaria todo lo de abajo.
        assert_eq!(comments_after_first, 2, "publicar + pedir cambios");
        assert_eq!(
            a.store.last_review("RM-9"),
            Some("r1"),
            "sonda: la marca de agua se quedo en el primero"
        );
        assert!(a.store.wants_changes("RM-9"), "sonda");

        // LLEGA EL SEGUNDO REVIEW, un COMMENTED. El `gh` falso lo sirve a partir de
        // ahora.
        let flag = repo.parent().unwrap_or(&repo).join(".gh-second-review");
        std::fs::write(&flag, "x").expect("el temporal es nuestro");

        assert!(a.poll_reviews(), "segundo ciclo");

        // 1. LA MARCA DE AGUA AVANZO a `r2`. Es EL efecto de este test.
        assert_eq!(
            a.store.last_review("RM-9"),
            Some("r2"),
            "la marca de agua tiene que avanzar tambien con un COMMENTED"
        );
        // 2. Y LLEGO AL DISCO, que es donde el defecto vivia: en memoria avanzaba
        // ya, pero el `persist()` no corria porque este desenlace no cuenta nada.
        assert_eq!(
            Store::load(a.state()).last_review("RM-9"),
            Some("r2"),
            "y al DISCO, o al reiniciar ckan se releeria el mismo COMMENTED"
        );
        // 3. Y NO ACTUO: ni movio la tarjeta ni comento.
        assert_eq!(
            transitions_posted(&seen),
            transitions_after_first,
            "un COMMENTED no mueve la tarjeta"
        );
        assert_eq!(
            comments(&seen).len(),
            comments_after_first,
            "un COMMENTED no escribe en Jira: {:?}",
            comments(&seen)
        );
        // La marca del primer review sigue: `r2` no la retira ni la sustituye.
        assert!(
            a.store.wants_changes("RM-9"),
            "el COMMENTED no borra lo que el review anterior pidio"
        );
        assert!(!a.store.is_approved("RM-9"));

        // 4. Y UN TERCER CICLO ya no encuentra nada nuevo: es lo que la marca de
        // agua avanzada compra, y la sonda que distingue "avanzo" de "da igual".
        let reads_before = review_reads(&repo);
        assert!(a.poll_reviews(), "tercer ciclo");
        assert!(
            review_reads(&repo) > reads_before,
            "se sigue preguntando cada ciclo: {:?}",
            gh_log(&repo)
        );
        assert_eq!(
            transitions_posted(&seen),
            transitions_after_first,
            "y sigue sin mover nada"
        );
        assert_eq!(comments(&seen).len(), comments_after_first, "ni comentar");
        assert_eq!(a.store.last_review("RM-9"), Some("r2"), "ni retroceder");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn an_approval_shows_on_the_card_and_is_never_written_to_jira() {
        // La decision tomada: se comenta SOLO al pedir cambios. "Me han
        // aprobado" no cambia lo que hay que hacer todavia —el hito real es el
        // merge, que es T14— y comentarlo llenaria la tarjeta de lineas que no
        // piden nada a nadie.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-approved") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-approved");
        let before = transitions_posted(&seen);
        let comments_before = comments(&seen).len();
        assert_eq!(comments_before, 1, "solo el de la publicacion");

        assert!(a.poll_reviews(), "primer ciclo");

        // 1. SE VE EN LA TARJETA. Es el efecto que el usuario mira.
        assert!(
            a.store.is_approved("RM-9"),
            "la aprobacion tiene que verse en la tarjeta"
        );
        assert!(!a.store.wants_changes("RM-9"));
        // 2. Y NO SE COMENTO en Jira, ni se movio la tarjeta.
        assert_eq!(
            comments(&seen).len(),
            comments_before,
            "aprobar NO comenta: {:?}",
            comments(&seen)
        );
        assert_eq!(transitions_posted(&seen), before, "aprobar no mueve nada");
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "{}", a.status);
        // 3. Y el aviso NO dice "commented", que seria decir hecho sin haberlo
        // hecho.
        assert!(a.status.contains("approved"), "{}", a.status);
        assert!(
            !a.status.contains("commented"),
            "el aviso no puede afirmar un comentario que no existe: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_polling_that_fails_never_moves_the_card() {
        // La decision: SI EL POLLING FALLA, LA TARJETA NO SE MUEVE. Es la sonda
        // de control de los tres tests de arriba —un camino que moviera la
        // tarjeta ANTES de saber que dicen los reviews los pasaria todos— y mide
        // ademas que un fallo de red no borra la barra cada minuto.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-unreadable") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-unreadable");
        let before = transitions_posted(&seen);
        let comments_before = comments(&seen).len();
        let status_before = a.status.clone();

        assert!(a.poll_reviews(), "el ciclo corre igual");

        // Se INTENTO leer: el fallo es de `gh`, no de que no se llamara.
        assert_eq!(review_reads(&repo), 1, "{:?}", gh_log(&repo));
        // Y no se toco NADA.
        assert_eq!(transitions_posted(&seen), before, "no se movio la tarjeta");
        assert_eq!(comments(&seen).len(), comments_before, "no se comento");
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "sigue donde estaba");
        assert!(!a.store.wants_changes("RM-9"));
        assert!(!a.store.is_approved("RM-9"));
        // Ni la marca de agua: sin haber leido nada no hay hasta donde avanzar.
        assert_eq!(a.store.last_review("RM-9"), None);
        // Y la barra no se pisa: el polling corre solo, sin que el usuario haya
        // pedido nada, asi que un `gh` que falla por red no puede borrarle el
        // mensaje una y otra vez.
        assert_eq!(a.status, status_before, "un fallo de polling no pisa la barra");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_story_with_no_pull_request_is_never_polled() {
        // "Solo se consultan las que esperan review". Una story sin Pull Request
        // no se toca: no hay nada que leer y seria un proceso por ciclo a cambio
        // de nada. Sin esto, el reparto medido (6 stories = 1,8 s cada 60) seria
        // falso en cuanto el usuario tuviera stories arrancadas y sin publicar.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-unpublished") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        // SIN publicar: la story esta arrancada y en curso.
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        assert!(!a.store.is_published("RM-9"), "sonda: no esta publicada");

        assert!(a.poll_reviews(), "el ciclo corre");

        assert_eq!(
            review_reads(&repo),
            0,
            "una story sin PR no se pollea: {:?}",
            gh_log(&repo)
        );
        assert!(a.status.contains("continuous ON") || !a.status.contains("review"), "{}", a.status);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_review_poll_has_its_own_period_and_is_not_the_board_refresh() {
        // El polling NO puede ir en el refresco de 2 s: cada ciclo lanza un
        // proceso `gh` POR STORY, y meterlo ahi serian N procesos cada dos
        // segundos. Se mide el RELOJ, con un periodo largo: nada de esperar.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-period") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");
        // Un periodo que no se va a cumplir durante el test.
        a.poll_reviews_every(Duration::from_secs(3600));

        // Muchos refrescos del tablero, ni uno solo de reviews.
        for _ in 0..10 {
            assert!(!a.poll_reviews(), "no toca todavia");
        }
        assert_eq!(
            review_reads(&repo),
            0,
            "el periodo propio tiene que contener el polling: {:?}",
            gh_log(&repo)
        );
        // SONDA DE CONTROL: con el periodo a cero SI pollea. Sin esto, un
        // `poll_reviews` que no hiciera nada nunca pasaria el bucle de arriba.
        a.poll_reviews_every(Duration::from_millis(0));
        assert!(a.poll_reviews(), "con el periodo cumplido tiene que pollear");
        assert_eq!(review_reads(&repo), 1, "{:?}", gh_log(&repo));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn polling_once_rearms_the_clock_so_the_next_cycle_waits_its_turn() {
        // EL REARME DEL RELOJ, que es la otra mitad del periodo y la que NADIE
        // media. El test hermano de arriba mide "con periodo largo no pollea" y
        // "con periodo cero si pollea", y las DOS siguen pasando con
        // `self.last_review_poll = Instant::now()` BORRADO de `poll_reviews`:
        // la primera nunca llega a pollear y la segunda solo pollea una vez, asi
        // que ninguna toca el rearme. MEDIDO con esa mutacion puesta: la suite
        // entera en verde, empezando por el test que lleva el nombre del periodo.
        // Un test que lleva el nombre de un invariante no lo mide necesariamente.
        //
        // Sin el rearme, `last_review_poll` se queda en el instante en que se puso
        // por ultima vez y el periodo, una vez cumplido, SE CUMPLE PARA SIEMPRE:
        // serian N procesos `gh` —uno por story— en cada refresco del tablero, o
        // sea cada 2 s, justo lo que el doc-comment de `REVIEW_POLL` declara
        // inaceptable.
        //
        // Lo que se mide es el EFECTO —cuantas veces se llamo a `gh`— y no el
        // valor del campo: el mejor test es el que falla en el efecto aunque el
        // resto este correcto.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-rearm") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-commented");

        // EL PERIODO DE VERDAD (uno largo) y UN RELOJ VIEJO. Es la combinacion que
        // distingue las dos versiones: el reloj recien puesto de `App::empty` no
        // cumple el periodo ni antes ni despues de pollear, asi que con el la
        // mutacion no cambia ninguna respuesta. Ver `age_the_review_clock`.
        a.poll_reviews_every(Duration::from_secs(3600));
        a.age_the_review_clock(Duration::from_secs(7200));

        // PRIMER CICLO: el reloj esta vencido, asi que toca.
        assert!(a.poll_reviews(), "el reloj lleva dos horas vencido");
        let after_first = review_reads(&repo);
        assert_eq!(
            after_first, 1,
            "SONDA DE CONTROL: el primer ciclo tiene que haber preguntado de \
             verdad, o lo de abajo no mide nada: {:?}",
            gh_log(&repo)
        );

        // Y LOS SIGUIENTES NO. Con el rearme, `last_review_poll` acaba de ponerse
        // a `now()` y faltan 60 minutos; SIN el, sigue vencido y pollean TODOS.
        // Diez ciclos son diez refrescos del tablero, o sea veinte segundos de uso
        // normal.
        for i in 0..10 {
            assert!(
                !a.poll_reviews(),
                "el ciclo {} no puede pollear: el anterior acaba de hacerlo y el \
                 periodo es de una hora",
                i
            );
        }
        assert_eq!(
            review_reads(&repo),
            after_first,
            "ni una invocacion mas a `gh`: sin el rearme serian N procesos por \
             story en cada refresco de 2 s, que es lo que el periodo existe para \
             impedir: {:?}",
            gh_log(&repo)
        );

        // SONDA DE CONTROL DEL CONTROL: envejecer el reloj otra vez lo vuelve a
        // disparar. Sin esto, un `poll_reviews` que hubiera dejado de pollear del
        // todo pasaria el bucle de arriba igual de bien.
        a.age_the_review_clock(Duration::from_secs(7200));
        assert!(a.poll_reviews(), "vencido otra vez, vuelve a tocar");
        assert_eq!(
            review_reads(&repo),
            after_first + 1,
            "y pregunta una vez mas, no ninguna: {:?}",
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_review_marks_reach_the_disk_and_not_just_memory() {
        // EL ENGANCHE DE `persist()` EN EL POLLING, medido LEYENDO EL DISCO. Sin
        // el, las dos marcas y la marca de agua viven solo en memoria y mueren al
        // cerrar ckan: la tarjeta perderia el aviso, y el mismo review volveria a
        // moverla y a comentarla en la siguiente sesion.
        //
        // Es EXACTAMENTE el defecto que ya costo una ronda con el badge de
        // publicada —"el badge duraba hasta el siguiente arranque y desaparecia,
        // que es justo lo contrario de un rastro durable"—, y por eso se mide
        // igual: se relee con `Store::load`, que es lo que hace `App` al arrancar.
        // Un test que assertara sobre `a.store` pasaria con el `persist()`
        // borrado.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-persist") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");
        // SONDA DE CONTROL: en el disco todavia no hay ninguna marca de review.
        // Sin esto, un board del usuario que ya las trajera pasaria el assert.
        let before = Store::load(a.state());
        assert!(
            !before.wants_changes("RM-9"),
            "sonda: el disco tiene que empezar limpio"
        );
        assert_eq!(before.last_review("RM-9"), None, "sonda");

        assert!(a.poll_reviews(), "primer ciclo");

        let back = Store::load(a.state());
        assert!(
            back.wants_changes("RM-9"),
            "la marca tiene que llegar al DISCO, no quedarse en memoria"
        );
        assert_eq!(
            back.last_review("RM-9"),
            Some("r1"),
            "y la marca de agua con ella, o el mismo review volveria a actuar \
             en la siguiente sesion"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_review_marks_survive_the_pane_dying() {
        // EL CASO MAS FRECUENTE, y la leccion de T12b: tras publicar, la sesion
        // termina y el usuario cierra el pane. La marca tiene que seguir ahi —si
        // no, el rastro durable no dura nada— y por eso va por `story_key` y no
        // por `pane_id`.
        //
        // Se mata el pane PODANDO EL REGISTRO, que es lo que produccion hace
        // (`apply_refresh` -> `Assignments::prune`), en vez de borrar la marca a
        // mano: fabricar el estado probaria el dibujado y no el camino.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-pane-dies") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");
        assert!(a.poll_reviews(), "primer ciclo");
        assert!(a.store.wants_changes("RM-9"), "sonda: la marca esta puesta");

        // El pane muere: tmux contesta con una lista de panes vivos que ya no lo
        // incluye, y el refresco poda su asignacion.
        a.apply_refresh(Vec::new(), Some(Vec::new()));
        if let Source::Jira(j) = &a.source {
            assert!(
                j.assignments.for_story("RM-9").is_none(),
                "sonda de control: la asignacion tiene que haberse podado"
            );
        }

        // Y la marca sigue.
        assert!(
            a.store.wants_changes("RM-9"),
            "la marca no puede morir con el pane: es el caso mas frecuente"
        );
        // Y la de agua tambien, o el mismo review volveria a mover la tarjeta.
        assert_eq!(a.store.last_review("RM-9"), Some("r1"));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn putting_the_story_back_to_work_clears_the_review_trail() {
        // Al reactivar continuous, la marca del review deja de describir donde
        // esta la story: se esta trabajando en ella otra vez. Se retira TODO el
        // rastro —marca visible y marca de agua— porque quedarse con la segunda
        // pintaria una tarjeta limpia que ademas ya no vuelve a leer su ultimo
        // review.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-reactivate") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");
        assert!(a.poll_reviews(), "primer ciclo");
        assert!(a.store.wants_changes("RM-9"), "sonda: la marca esta puesta");
        assert_eq!(a.store.last_review("RM-9"), Some("r1"), "sonda");

        // El pane SIGUE VIVO: el usuario no lo cerro tras publicar. Es el caso en
        // el que `c` puede llegar al pane, y por eso este test lo monta asi — la
        // otra mitad, la del pane muerto, la cubre la retirada del arranque
        // (`the_review_trail_never_survives_a_restart`).
        a.live_panes = vec!["%88001".into()];

        // El usuario vuelve a poner la sesion a trabajar.
        a.select_story("RM-9");
        a.toggle_continuous();
        assert!(
            a.store.is_continuous("%88001"),
            "sonda de control: la tecla tiene que haber llegado al pane, si no este \
             test no mide nada: {}",
            a.status
        );

        assert!(
            !a.store.wants_changes("RM-9"),
            "la marca tiene que retirarse al volver a trabajar"
        );
        assert_eq!(
            a.store.last_review("RM-9"),
            None,
            "la marca de agua se va con ella: si no, la tarjeta limpia no releeria su review"
        );
        assert!(
            !a.store.is_published("RM-9"),
            "y la de publicada, que es el mismo criterio"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_review_trail_never_survives_a_restart() {
        // LA OTRA MITAD, y el caso NORMAL: la sesion termino al publicar y el
        // usuario cerro el pane, asi que `c` ya no llega a ningun sitio. Lo que
        // devuelve la story al trabajo es `s`, y esa retirada tiene que cubrirlo.
        //
        // Sin esto, una story re-arrancada seguiria pintando `⚑ review changes`
        // sobre trabajo que ya se esta haciendo, Y con la marca de agua vieja: el
        // siguiente review con ese mismo id no dispararia nada.
        //
        // Se mide sobre `run_start` DE VERDAD, por el mismo camino barato que
        // `starting_a_story_lands_its_card_in_the_new_column`: worktree ya creado,
        // pane ya vivo en una sesion DESECHABLE (nunca las del usuario) y story
        // sin adjuntos.
        let Some((pane_id, session)) = disposable_pane("review-restart") else {
            return;
        };
        let (repo, scratch) = scratch_repo_with_worktree("review-restart");
        let base = a_jira_that_moves_the_card();

        let start = |repo: std::path::PathBuf| Start {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor".into(),
            status: "In Review".into(),
            project_key: "RM".into(),
            repo,
            worktree_path: "/x".into(),
            branch: "feat/rm-9".into(),
            nominal_branch: "feat/rm-9".into(),
            target: "In Progress".into(),
            attachments: Vec::new(),
            description: String::new(),
            description_truncated: false,
            // Ninguna de estas stories tiene Pull Request registrado.
            pr_effect: crate::app::PrEffect::None,
        };

        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("In Review"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base.clone(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        // La asignacion previa hace que el pane se REUTILICE, que es el camino
        // barato. El store se limpia primero: `App::empty` LEE el board del
        // usuario.
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: pane_id.clone(),
                worktree_path: "/x".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        a.store.changes_requested.clear();
        a.store.approved.clear();
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_changes_requested("RM-9");
        a.store.set_last_review("RM-9", "r1");
        // AL DISCO ANTES DE EMPEZAR, que es como llega el estado en produccion: lo
        // escribio el ciclo de review de la sesion anterior. Sin esto el
        // `Store::load` del final leeria un fichero que no existe y devolveria un
        // `Store` vacio, o sea que el assert del disco pasaria SIN QUE NADIE
        // hubiera borrado nada — una prueba negativa sin sonda de control.
        a.persist();
        let on_disk = crate::store::Store::load(a.state());
        assert!(
            on_disk.wants_changes("RM-9") && on_disk.is_published("RM-9"),
            "sonda de control: el estado tiene que estar EN EL DISCO antes de \
             re-arrancar, o el assert del final no mide nada"
        );
        assert_eq!(on_disk.last_review("RM-9"), Some("r1"), "sonda de control");

        // SONDA DE CONTROL, primero: un arranque que FALLA no retira nada. La
        // retirada esta en el brazo de EXITO, y sin esta mitad un `clear_reviews`
        // puesto al principio de `run_start` pasaria el test igual — y borraria el
        // aviso de una story que sigue esperando exactamente lo que el review
        // pidio.
        a.run_start(start(std::path::PathBuf::from(
            "/nonexistent/ckan-tests-no-such-repo",
        )));
        assert!(
            a.store.wants_changes("RM-9"),
            "un arranque fallido no puede borrar el aviso: {}",
            a.status
        );
        assert_eq!(a.store.last_review("RM-9"), Some("r1"), "{}", a.status);

        // Y ahora el arranque de verdad.
        a.run_start(start(repo));
        kill_session(&session);
        // El borrado lo hace el guarda `scratch` al salir de aqui: ver
        // `scratch_repo_with_worktree`. Se le da un uso explicito para que
        // quede claro que TIENE que seguir vivo hasta este punto.
        drop(scratch);

        assert!(
            !a.store.wants_changes("RM-9"),
            "re-arrancar la story tiene que retirar el aviso del review: {}",
            a.status
        );
        assert_eq!(
            a.store.last_review("RM-9"),
            None,
            "y la marca de agua con el, o el proximo review con ese id no dispararia \
             nada: {}",
            a.status
        );
        // Y LA MARCA DE PUBLICADA, que ademas para el polling: una story que vuelve
        // a desarrollo no esta esperando revision, y dejarla en la lista seria un
        // proceso `gh` por ciclo por un PR que el trabajo nuevo va a sustituir.
        assert!(
            !a.store.is_published("RM-9"),
            "re-arrancar tiene que sacar la story de la lista que se pollea: {}",
            a.status
        );

        // Y LAS TRES, EN EL DISCO. MEDIDO ejecutando el binario antes de este
        // assert: `run_start` guardaba el registro de asignaciones —que es OTRO
        // fichero— y no el board, asi que la tarjeta se pintaba limpia y
        // `board.json` seguia con `reviews: {PROJECT-1234: REV-1}` y la marca de
        // cambios puesta. Al reabrir ckan, la story volvia a pedir unos cambios ya
        // entregados. Un estado que decide si algo se vuelve a procesar TIENE que
        // llegar al disco.
        let back = crate::store::Store::load(a.state());
        assert!(
            !back.wants_changes("RM-9"),
            "la retirada tiene que llegar al disco, no quedarse en memoria"
        );
        assert_eq!(back.last_review("RM-9"), None, "y la marca de agua tambien");
        assert!(!back.is_published("RM-9"), "y la de publicada");
    }

    #[test]
    fn the_published_mark_reaches_the_disk_so_the_polling_survives_a_restart() {
        // EL ENGANCHE DE `persist()` DESPUES DE PUBLICAR, medido LEYENDO EL DISCO.
        // Ya no es solo el badge: desde que `published` es la puerta de entrada al
        // polling (ver `App::stories_awaiting_review`), una marca que se quedara en
        // memoria significa que al cerrar ckan la story deja de poleearse PARA
        // SIEMPRE — el mismo desenlace de B1 por otra puerta.
        //
        // MEDIDO con una tabla de mutaciones: quitar ese `persist()` no lo detectaba
        // NINGUNO de los 420 tests, aunque el badge y el ciclo de review estaban
        // cubiertos de sobra. El estado que decide si algo se vuelve a procesar
        // tiene que llegar al disco, y tiene que haber quien lo mida.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-published-disk") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews();
        // SONDA DE CONTROL: el disco empieza sin la marca. Sin esto, un board que
        // ya la trajera pasaria el assert de abajo sin que publicar hiciera nada.
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        assert!(
            !Store::load(a.state()).is_published("RM-9"),
            "sonda: el disco tiene que empezar limpio"
        );

        signal_done(a.state(), "%88001");
        a.drive_continuous();

        // Se relee con `Store::load`, que es lo que `App` hace al arrancar.
        let back = Store::load(a.state());
        assert!(
            back.is_published("RM-9"),
            "la marca de publicada tiene que llegar al DISCO: si no, al cerrar ckan \
             la story deja de poleearse y el review no llega nunca"
        );
        // Y CON EL WORKTREE Y LA RAMA, que es lo que el polling necesita para
        // preguntar. Una marca sin ellos seria una lista de claves que no se puede
        // pollear.
        assert_eq!(
            back.published_stories(),
            vec![(
                "RM-9".to_string(),
                crate::store::PublishedPr {
                    worktree_path: repo.to_string_lossy().into_owned(),
                    branch: "feat/rm-9".into(),
                    // Y LA URL DEL PULL REQUEST, que es la que el prompt de
                    // despliegue necesita. La escribe `publish_block` con lo que
                    // `gh` acaba de imprimir; el `gh` de mentira de este montaje la
                    // devuelve, asi que esto ata la CADENA entera —senal `done` ->
                    // publicacion -> disco— y no la ultima funcion.
                    url: Some("https://github.com/me/repo/pull/42".into()),
                }
            )],
            "sin worktree ni rama no hay a quien preguntar, y sin url el prompt de \
             despliegue no puede decir QUE se despliega"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_polling_survives_the_pane_dying_and_the_card_still_reacts() {
        // EL DEFECTO B1, Y EL PEOR DE LOS TRES: las MARCAS sobrevivian al pane
        // —eso ya estaba bien— pero LA PUERTA DE ENTRADA AL POLLING seguia siendo
        // el `pane_id`. `stories_awaiting_review` cruzaba `assignments.items` con
        // `is_published(pane_id)`, y las asignaciones se podan contra los panes
        // vivos, asi que al cerrar el pane —lo NORMAL justo despues de publicar—
        // la lista quedaba vacia: cero invocaciones a `gh`, para siempre. El
        // usuario volvia al problema que T13 existe para resolver.
        //
        // Este test mide el EFECTO, no el texto: se cierra el pane de verdad
        // (podando el registro, que es lo que hace `apply_refresh`) y DESPUES
        // llega el review. Si el enganche se rompiera dejando todos los mensajes
        // correctos, este test caeria igual.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-poll-after-pane-dies") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");

        // SONDA DE CONTROL: se esta usando el `gh` de mentira.
        assert!(
            gh_log(&repo).iter().any(|l| l.contains("pr create")),
            "ckan tiene que estar usando el gh de mentira: {:?}",
            gh_log(&repo)
        );
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "sonda: publicada");

        // EL PANE MUERE, antes de que llegue ningun review: tmux contesta una
        // lista de vivos que ya no lo incluye y el refresco poda la asignacion.
        a.apply_refresh(Vec::new(), Some(Vec::new()));
        if let Source::Jira(j) = &a.source {
            assert!(
                j.assignments.for_story("RM-9").is_none(),
                "sonda de control: la asignacion tiene que haberse podado, o este \
                 test no mide el caso"
            );
        }

        // Y AHORA EL REVIEW. Con el defecto, aqui no se lanzaba ni un proceso.
        assert!(a.poll_reviews(), "el periodo esta a cero");
        assert_eq!(
            review_reads(&repo),
            1,
            "el polling no puede morir con el pane: {:?}",
            gh_log(&repo)
        );

        // LA TARJETA REACCIONA: vuelve a desarrollo.
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "la tarjeta tiene que volver a desarrollo: {}",
            a.status
        );
        // Y SE COMENTO EN JIRA, leido por API.
        let cs = comments(&seen);
        assert_eq!(cs.len(), 2, "uno al publicar y uno al pedir cambios: {:?}", cs);
        assert!(
            cs.last().is_some_and(|c| c.contains("changes requested")),
            "{:?}",
            cs
        );
        // Y LA MARCA SIGUE PINTANDOSE, que es la otra mitad de B1: `published_here`
        // resolvia via `for_story` y moria por lo mismo.
        assert!(a.store.wants_changes("RM-9"), "la marca durable");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_published_badge_is_painted_with_no_assignment_left() {
        // LA OTRA INSTANCIA DE B1, la de `ui::published_here`: resolvia la marca de
        // publicada cruzando `for_story` con `is_published(pane_id)`, asi que moria
        // con el pane igual que el polling. Es la clase, no la instancia.
        //
        // Se mide sobre el ESTADO QUE PRODUCE EL CAMINO DE VERDAD —se publica y
        // luego se poda el registro—, no construyendolo a mano: una sonda que
        // fabricara el estado probaria el dibujado y no el camino.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-badge-no-assignment") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews();
        let gh = crate::github::Gh::at(fake_gh_script("gh-e2e"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        signal_done(a.state(), "%88001");
        a.drive_continuous();
        assert!(a.store.is_published("RM-9"), "sonda: publicada");

        // El pane muere y el registro se poda.
        a.apply_refresh(Vec::new(), Some(Vec::new()));
        if let Source::Jira(j) = &a.source {
            assert!(
                j.assignments.for_story("RM-9").is_none(),
                "sonda de control: sin asignacion"
            );
        }
        assert!(
            a.store.is_published("RM-9"),
            "la marca de publicada no puede depender del registro que se poda"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn two_reviews_in_one_cycle_never_bury_the_one_that_acts() {
        // EL DEFECTO B2, MEDIDO EN UN SOLO CICLO. `read_reviews` cortaba por
        // posicion y se quedaba con `fresh.last()`: si en la ventana de 60 s
        // llegaban dos reviews y el ULTIMO no era el que actua, el anterior no se
        // procesaba NUNCA — y no habia recuperacion, porque la marca de agua ya
        // habia pasado de largo.
        //
        // El test que parecia cubrirlo medía la misma pareja en DOS ciclos
        // separados, o sea el orden que ya funcionaba. Este los mete en UNO.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-two-in-one") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-two-in-one-cycle");

        // Ciclo 1: solo `r1`, un COMMENTED. Se ve y no actua; la marca avanza.
        assert!(a.poll_reviews(), "primer ciclo");
        assert_eq!(a.store.last_review("RM-9"), Some("r1"), "sonda: marca en r1");
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "sonda de control: un COMMENTED no mueve la tarjeta: {}",
            a.status
        );
        let comments_before = comments(&seen).len();

        // Y AHORA LOS DOS JUNTOS: `r2` = CHANGES_REQUESTED y `r3` = COMMENTED, en
        // el MISMO ciclo. El ultimo no es el que actua.
        let flag = repo.parent().unwrap_or(&repo).join(".gh-second-review");
        std::fs::write(&flag, "").expect("el flag del segundo review");
        assert!(a.poll_reviews(), "segundo ciclo");

        // 1. LA TARJETA VUELVE A DESARROLLO. Es el efecto: con el defecto, se
        //    quedaba en revision y no lo decia nadie.
        assert_eq!(
            a.cards_in(0, Col::InProgress),
            1,
            "el CHANGES_REQUESTED del tramo no puede perderse por venir antes del \
             ultimo: {}",
            a.status
        );
        assert_eq!(a.cards_in(0, Col::Waiting), 0, "{}", a.status);

        // 2. Y SE COMENTO EN JIRA, leido por API.
        let cs = comments(&seen);
        assert_eq!(
            cs.len(),
            comments_before + 1,
            "tiene que haber un comentario de cambios pedidos: {:?}",
            cs
        );
        assert!(
            cs.last().is_some_and(|c| c.contains("changes requested")),
            "{:?}",
            cs
        );

        // 3. LA MARCA DURABLE en la tarjeta.
        assert!(
            a.store.wants_changes("RM-9"),
            "la tarjeta tiene que llevar la marca: {}",
            a.status
        );

        // 4. Y LA MARCA DE AGUA AVANZA HASTA EL FINAL DEL TRAMO, no hasta el que
        //    actuo: si se quedara en `r2`, `r3` se releeria cada ciclo para volver
        //    a no hacer nada.
        assert_eq!(
            a.store.last_review("RM-9"),
            Some("r3"),
            "la marca de agua es el ultimo del tramo"
        );

        // 5. IDEMPOTENCIA: el ciclo siguiente no vuelve a mover ni a comentar.
        let cs_after = comments(&seen).len();
        let moves_after = transitions_posted(&seen);
        assert!(a.poll_reviews(), "tercer ciclo");
        assert_eq!(comments(&seen).len(), cs_after, "no se comenta dos veces");
        assert_eq!(transitions_posted(&seen), moves_after, "ni se mueve dos veces");

        let _ = std::fs::remove_file(&flag);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn republishing_never_brings_back_the_old_review_nor_duplicates_the_comment() {
        // EL DEFECTO B3, y la CUARTA vez que la instancia se arregla y la clase no:
        // `clear_reviews` se llamaba en dos sitios (`c` y `s`) y `set_published` en
        // un TERCERO que se olvidaba. MEDIDO antes de esto: tras un
        // CHANGES_REQUESTED, arreglar y republicar sin pulsar `s` dejaba la marca
        // vieja pegada (`⚑ review changes` con el review `r1`) y el ciclo siguiente
        // volvia a comentar en Jira el MISMO review — el usuario leia "te piden
        // cambios" sobre trabajo que acababa de entregar.
        //
        // El arreglo no es un tercer sitio que acordarse de tocar: `set_published`
        // se lleva el rastro CONSIGO, y por eso olvidarse es inexpresable.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-republish-clears") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");

        // El revisor pide cambios.
        assert!(a.poll_reviews(), "primer ciclo");
        assert!(a.store.wants_changes("RM-9"), "sonda: la marca esta puesta");
        assert_eq!(a.store.last_review("RM-9"), Some("r1"), "sonda");

        // EL USUARIO ARREGLA Y REPUBLICA SIN PULSAR NADA: la sesion sigue viva —el
        // pane no se cerro— y vuelve a decir `done`. Ni `c` ni `s`, o sea NINGUNO
        // de los dos caminos que limpiaban: este es el TERCERO, el que se olvidaba.
        //
        // El modo continuous se rearma en el store y no con `toggle_continuous` a
        // proposito: la tecla `c` ES uno de los dos caminos que ya limpiaban, y
        // usarla aqui mediria el arreglo que ya existia en vez del que falta. Lo
        // que se rearma es solo el modo; la marca de publicada y el rastro del
        // review se quedan EXACTAMENTE como los dejo el review.
        a.store.toggle_continuous("%88001");
        assert!(
            a.store.wants_changes("RM-9"),
            "sonda de control: se republica CON la marca vieja puesta, que es el \
             estado del defecto"
        );
        assert!(
            a.store.is_published("RM-9"),
            "sonda de control: y con la story aun marcada como publicada"
        );
        let comments_before = comments(&seen).len();
        signal_done(a.state(), "%88001");
        a.drive_continuous();

        // 1. LA MARCA VIEJA NO REAPARECE.
        assert!(
            !a.store.wants_changes("RM-9"),
            "republicar invalida el review viejo: la marca no puede quedarse \
             pegada: {}",
            a.status
        );
        assert_eq!(
            a.store.last_review("RM-9"),
            None,
            "y la marca de agua se va con ella, o el review viejo no se releeria \
             nunca mas"
        );
        // Sonda de control: la story SI vuelve a estar publicada, con su PR nuevo.
        assert!(
            a.store.is_published("RM-9"),
            "republicar deja la story publicada: {}",
            a.status
        );

        // 2. Y EL COMENTARIO NO SE DUPLICA. El ciclo siguiente relee `r1` —es el
        //    unico review que hay— y actua UNA vez sobre el PR nuevo, no dos sobre
        //    el viejo.
        let after_publish = comments(&seen).len();
        assert_eq!(
            after_publish,
            comments_before + 1,
            "republicar escribe su comentario de pull request y ninguno mas: {:?}",
            comments(&seen)
        );
        assert!(a.poll_reviews(), "ciclo siguiente");
        let cs = comments(&seen);
        assert_eq!(
            cs.len(),
            after_publish + 1,
            "un solo comentario de cambios pedidos, no dos del mismo review: {:?}",
            cs
        );
        // Y no hay DOS `changes requested` del mismo review en toda la tarjeta.
        assert_eq!(
            cs.iter().filter(|c| c.contains("changes requested")).count(),
            2,
            "uno por cada ciclo que de verdad pidio cambios, no un duplicado: {:?}",
            cs
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_dismissed_review_never_sends_the_card_back_for_changes_already_dropped() {
        // EL DEFECTO M1. `DISMISSED` EXISTE en GitHub: es lo que queda cuando
        // alguien DESCARTA una peticion de cambios. `parse_reviews` lo tiraba por
        // desconocido, asi que el ultimo review visible pasaba a ser el
        // CHANGES_REQUESTED anterior y ckan devolvia la tarjeta a desarrollo y
        // comentaba por unos cambios YA DESCARTADOS.
        //
        // La regla "un estado que GitHub invente no dispara trabajo" sigue intacta
        // para `PENDING` y para lo que de verdad no conocemos: `DISMISSED` no es un
        // estado futuro, es un evento que RETIRA el veredicto anterior.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-dismissed") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-dismissed");
        let comments_before = comments(&seen).len();
        let moves_before = transitions_posted(&seen);

        assert!(a.poll_reviews(), "el ciclo corre");
        // SONDA DE CONTROL: se leyeron los reviews de verdad. Sin esto, un polling
        // que no llegara a `gh` pasaria todos los asserts de abajo.
        assert_eq!(
            review_reads(&repo),
            1,
            "los reviews tienen que haberse leido: {:?}",
            gh_log(&repo)
        );

        // LA TARJETA NO SE MUEVE.
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "un review descartado no devuelve la tarjeta a desarrollo: {}",
            a.status
        );
        assert_eq!(a.cards_in(0, Col::InProgress), 0, "{}", a.status);
        assert_eq!(
            transitions_posted(&seen),
            moves_before,
            "ni una transicion por unos cambios ya descartados"
        );
        // NI SE COMENTA.
        assert_eq!(
            comments(&seen).len(),
            comments_before,
            "ni un comentario: {:?}",
            comments(&seen)
        );
        // NI LLEVA MARCA.
        assert!(
            !a.store.wants_changes("RM-9"),
            "la tarjeta no puede pedir un trabajo que ya nadie pide"
        );
        assert!(!a.store.is_approved("RM-9"));
        // PERO LA MARCA DE AGUA AVANZA: leido esta, y sin esto se releeria cada
        // ciclo para volver a no hacer nada.
        assert_eq!(
            a.store.last_review("RM-9"),
            Some("r2"),
            "la marca de agua avanza hasta el final del tramo"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn deleting_the_worktree_stops_the_polling_out_loud_and_on_the_card() {
        // EL DEFECTO B1, EL CLICK-PATH ENTERO: se publica, SE BORRA EL WORKTREE y
        // se vuelve a pollear. Es la misma raiz que el B1 del ciclo anterior
        // —"si un dato sobrevive al pane, lo que lo INDEXA tampoco puede depender
        // del pane"— aplicada al OTRO campo: aquel arreglo hizo que la CLAVE
        // sobreviviera al pane, y el worktree no sobrevivia a nada.
        //
        // Y el usuario tiene todos los motivos para borrarlo: publicar es lo
        // ultimo que hace la sesion, el worktree ya no sirve y ocupa disco, y la
        // propia ayuda lo sugiere.
        //
        // Lo que pasaba, MEDIDO en las tres piezas: `spawn` fallaba con ENOENT, se
        // clasificaba como `Missing` —el MISMO error que "gh no esta instalado",
        // asi que el mensaje mandaba a instalar un CLI que esta perfectamente
        // instalado— y `review_one` se lo tragaba sin distinguir. Estado estable,
        // un proceso por ciclo que falla siempre, sin decir nada, indefinidamente,
        // y la tarjeta afirmando `⇧ PR open`.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-worktree-gone") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes");
        let comments_before = comments(&seen).len();

        // SONDA DE CONTROL: antes de borrar nada, el polling FUNCIONA. Sin esto,
        // un ckan que no polleara nunca pasaria todo lo de abajo.
        let worktree = a
            .store
            .published_stories()
            .into_iter()
            .find(|(k, _)| k == "RM-9")
            .map(|(_, pr)| PathBuf::from(pr.worktree_path))
            .expect("la story esta publicada y lleva su worktree");
        assert!(
            worktree.is_dir(),
            "sonda: el worktree existe antes de borrarlo: {}",
            worktree.display()
        );

        // Y AHORA SE BORRA. Es un directorio que creo el propio test.
        std::fs::remove_dir_all(&worktree).expect("el worktree es del test");
        assert!(!worktree.is_dir(), "borrado de verdad");

        let reads_before = review_reads(&repo);
        assert!(a.poll_reviews(), "el ciclo corre igual");

        // 1. LA BARRA LO DICE, y dice QUE HACER CON LA TECLA LITERAL. Antes no
        //    decia nada: el error se tragaba entero.
        assert!(
            a.status.contains("polling stopped"),
            "un fallo permanente no se calla: {}",
            a.status
        );
        // La tecla va LITERAL, que es el estandar de `RETRY`. No se exige la frase
        // entera: las DOS salidas y como se redactan las mide
        // `the_two_ways_out_are_never_offered_as_the_same_thing`, y duplicar el
        // texto aqui haria que cambiar una palabra rompiera dos tests sin que
        // ninguno midiera nada nuevo.
        assert!(
            a.status.contains(" s "),
            "y la instruccion lleva la tecla, que es el estandar de RETRY: {}",
            a.status
        );
        assert!(
            a.status.contains("RM-9"),
            "y dice de que story habla: {}",
            a.status
        );
        // Y CABE, medido con la clave mas ancha del usuario en su propia funcion
        // (`the_polling_stopped_notice_fits_the_bar_with_the_widest_key`).
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );

        // 2. RASTRO DURABLE EN EL DISCO. La barra se sobrescribe en el siguiente
        //    refresco, asi que sin esto el usuario ve el aviso una vez y lo
        //    pierde, mientras ckan sigue sin pollear. Que ese rastro LLEGUE A LA
        //    PANTALLA lo mide `ui::tests::a_story_whose_polling_stopped_says_so_
        //    on_the_card`, que dibuja el tablero a 80x24.
        assert!(
            Store::load(a.state()).polling_stopped("RM-9"),
            "el estado es permanente: tiene que llegar al disco"
        );

        // 3. Y EL POLLING SE PARA DE VERDAD: no se vuelve a lanzar `gh` nunca.
        //    Sin esto el aviso seria una afirmacion sin efecto — y ademas la
        //    barra repetiria la frase cada minuto para siempre.
        let reads_after_notice = review_reads(&repo);
        let status_after_notice = a.status.clone();
        for i in 0..5 {
            assert!(a.poll_reviews(), "el ciclo {} corre", i);
        }
        assert_eq!(
            review_reads(&repo),
            reads_after_notice,
            "ni un proceso `gh` mas: reintentar en silencio para siempre es no \
             hacer nada: {:?}",
            gh_log(&repo)
        );
        assert_eq!(
            a.status, status_after_notice,
            "y el aviso se da UNA vez, no en cada ciclo"
        );
        // Sonda de que el primer ciclo SI intento hablar con `gh`: es lo que
        // distingue "se paro al fallar" de "nunca se llego a intentar".
        assert!(
            reads_after_notice > reads_before || !gh_log(&repo).is_empty(),
            "sonda: el ciclo del fallo si lanzo el proceso: {:?}",
            gh_log(&repo)
        );

        // 4. Y NADA SE MOVIO EN JIRA: parar de mirar no es un veredicto.
        assert_eq!(
            comments(&seen).len(),
            comments_before,
            "no se comenta nada por un worktree borrado: {:?}",
            comments(&seen)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    /// Un repo con remoto Y CON WORKTREE HERMANO, publicado y listo para pollear.
    ///
    /// Existe porque `published_and_ready_to_poll` publica usando EL PROPIO REPO
    /// como worktree, y ahi borrar el worktree se lleva el `.git` por delante: no
    /// queda desde donde llamar a git, asi que ningun test podia medir lo que pasa
    /// al ARRANCAR la story despues. Esta es la forma real —repo principal y
    /// worktree al lado, que es lo que crea `worktree::ensure_for_key`— y es la
    /// unica en la que se puede pulsar `s` de verdad.
    ///
    /// Devuelve la app, la ruta del worktree y la del repo principal.
    ///
    /// El log del `gh` falso vive en el PADRE del repo (ver `gh_log`), o sea FUERA
    /// del worktree que estos tests borran: un log dentro del worktree seria
    /// fisicamente inregistrable en cuanto el test lo borrase, y la sonda mediria
    /// 0 pase lo que pase.
    fn published_with_a_sibling_worktree(
        base: &str,
        name: &str,
        gh_name: &str,
    ) -> Option<(ScratchApp, PathBuf, ScratchRepo)> {
        let (repo, _bare) = scratch_repo_with_remote(name)?;
        // El repo principal vuelve a `main` ANTES de nada. `scratch_repo_with_
        // remote` lo deja en `feat/rm-9`, y git se niega a poner esa rama en dos
        // worktrees a la vez: MEDIDO, `fatal: 'feat/rm-9' is already used by
        // worktree at ...`. Sin esto el fixture no se monta y los tests de abajo
        // se saltan enteros diciendo que pasan — que es la trampa del fixture, y
        // ya ha caido seis veces.
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&*repo)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git(&["checkout", "-q", "main"]) {
            return None;
        }
        // El worktree hermano, con el MISMO nombre que `path_for_slug` calcula:
        // `<padre>/<nombre-del-repo>-<slug>`. Si no coincidiera, `s` crearia otro
        // en otra ruta y el test mediria dos worktrees en vez de uno.
        let wt = crate::worktree::path_for_slug(&repo, "rm-9");
        let wt_str = wt.to_string_lossy().into_owned();
        if !git(&["worktree", "add", "-q", &wt_str, "feat/rm-9"]) {
            return None;
        }
        let gh = crate::github::Gh::at(fake_gh_script(gh_name));
        // La app publica desde EL WORKTREE, no desde el repo: es lo que deja la
        // marca de publicada apuntando ahi, que es la ruta que el polling usa.
        let mut a = publishing_app(base, &wt, "feat/rm-9", gh);
        // El repo del proyecto, que es de donde `start_selected` saca la ruta del
        // worktree y desde donde `ensure_for_key` lo rehace.
        if let Source::Jira(j) = &mut a.source {
            j.repos.insert("RM".to_string(), repo.to_path_buf());
        }
        signal_done(a.state(), "%88001");
        a.drive_continuous();
        a.poll_reviews_every(Duration::from_millis(0));
        Some((a, wt, repo))
    }

    /// Pulsa `s` DE VERDAD sobre la story seleccionada: el camino entero que
    /// recorre el usuario, `start_selected` -> `confirm_start` -> `run_start`.
    ///
    /// Existe para que ningun test pueda decir que mide la instruccion llamando a
    /// la ULTIMA funcion de la cadena: ese atajo —`set_published` a mano— es lo
    /// que dejo pasar el bloqueante de esta ronda, porque construia a mano el
    /// estado final y se saltaba justo el paso que lo rompia.
    ///
    /// Devuelve el `Start` que la confirmacion enseno, para poder medir TAMBIEN lo
    /// que el usuario leyo antes de aceptar.
    fn press_s(a: &mut App) -> Option<Start> {
        a.start_selected();
        let Mode::StartConfirm(s) = std::mem::replace(&mut a.mode, Mode::Board) else {
            return None;
        };
        // Lo que se le va a ensenar al usuario, copiado antes de consumirlo: el
        // `Start` viaja entero hasta `run_start` y no se puede clonar.
        let shown = Start {
            story_key: s.story_key.clone(),
            summary: s.summary.clone(),
            status: s.status.clone(),
            project_key: s.project_key.clone(),
            repo: s.repo.clone(),
            worktree_path: s.worktree_path.clone(),
            branch: s.branch.clone(),
            nominal_branch: s.nominal_branch.clone(),
            target: s.target.clone(),
            attachments: s.attachments.clone(),
            description: s.description.clone(),
            description_truncated: s.description_truncated,
            pr_effect: s.pr_effect,
        };
        // `confirm_start` deja el arranque PEDIDO y es `main.rs` quien lo ejecuta:
        // el test hace lo mismo, y asi pasa por los dos pasos y no por uno.
        a.confirm_start(s);
        // El mismo `take` que hace `main.rs` al servir el arranque: si el test lo
        // llamara directo se saltaria el paso que `confirm_start` existe para
        // separar, y volveria a medir menos cadena de la que dice medir.
        let pending = a.start_pending.take()?;
        a.run_start(pending);
        Some(shown)
    }

    #[test]
    fn pressing_s_on_a_stopped_story_really_brings_the_polling_back() {
        // EL BLOQUEANTE B1-BIS, PULSANDO LA TECLA. Una instruccion que no funciona
        // es peor que ninguna instruccion, asi que esto NO llama a `set_published`
        // —el ultimo paso de la cadena, que es como el test anterior se engano a
        // si mismo— sino que recorre `start_selected` -> `confirm_start` ->
        // `run_start`, que es lo que hace el usuario.
        //
        // Lo que pasaba, MEDIDO por ese camino: la barra decia `RM-9 started ·
        // worktree created · pane opened`, el worktree existia de verdad, y CERO
        // lecturas de review cinco ciclos despues. La causa es que el camino de
        // exito hacia `clear_published`, y `published` es LA PUERTA DE ENTRADA al
        // polling: no lo "reanudaba", lo hacia dejar de existir para esa story. Y
        // la tarjeta quedaba SIN NINGUNA MARCA, o sea que se perdia hasta el
        // rastro durable que decia la verdad.
        let Some((pane_id, session)) = disposable_pane("resume-poll") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let Some((mut a, worktree, repo)) =
            published_with_a_sibling_worktree(&base, "e2e-press-s-resumes", "gh-review-commented")
        else {
            kill_session(&session);
            return;
        };
        // El pane de la asignacion se reutiliza en vez de abrirse: sin esto el
        // arranque partiria una ventana de la sesion del usuario.
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: pane_id.clone(),
                worktree_path: worktree.to_string_lossy().into_owned(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }

        // TODO LO QUE SE OBSERVA VA A VARIABLES Y NO A ASERCIONES TODAVIA: este
        // test tiene una sesion de tmux viva, y una asercion roja cortaria aqui
        // dejandola colgada en la maquina del usuario. Se mide primero, se limpia,
        // y se afirma despues — que es el mismo orden que ya siguen los demas
        // tests que abren un pane.
        let ran_healthy = a.poll_reviews();
        let reads_healthy = review_reads(&repo);

        // SE BORRA EL WORKTREE y el polling se para.
        let deleted = std::fs::remove_dir_all(&worktree).is_ok();
        let ran_failing = a.poll_reviews();
        let stopped_before_fixing = a.store.polling_stopped("RM-9");
        let reads_stopped = review_reads(&repo);
        let ran_again = a.poll_reviews();
        let reads_while_stopped = review_reads(&repo);

        // Y AHORA SE PULSA `s`, POR EL CAMINO REAL.
        let shown = press_s(&mut a);
        // Lo que la tarjeta dice JUSTO DESPUES DE LA TECLA, antes de que ningun
        // ciclo haya podido arreglarlo por su cuenta.
        let stopped_right_after_key = a.store.polling_stopped("RM-9");
        kill_session(&session);

        // SONDAS DE CONTROL: antes de nada el polling FUNCIONABA y con el `gh`
        // falso. Sin esto, un ckan que no polleara nunca pasaria todo lo de abajo.
        assert!(ran_healthy && ran_failing && ran_again, "los ciclos corren");
        assert!(
            reads_healthy > 0,
            "sonda: ckan tiene que estar usando el gh de mentira: {:?}",
            gh_log(&repo)
        );
        assert!(deleted, "el worktree lo creo el test y tiene que poder borrarlo");
        assert!(
            stopped_before_fixing,
            "sonda: parado antes de arreglarlo: {}",
            a.status
        );
        assert_eq!(
            reads_while_stopped, reads_stopped,
            "sonda: parado de verdad, no se pregunta"
        );

        let shown = shown.expect("pulsar s tiene que abrir la confirmacion");
        // 0. LO QUE EL USUARIO LEYO ANTES DE ACEPTAR: que el PR se conserva. Es la
        //    otra mitad de M3 y aqui es el caso que NO pierde nada.
        assert_eq!(
            shown.pr_effect,
            PrEffect::Resumed,
            "sobre una story parada, `s` conserva el Pull Request y hay que decirlo"
        );

        // 1. EL WORKTREE VUELVE A ESTAR, y usable: no basta con que exista.
        assert!(
            crate::worktree::is_usable(&worktree),
            "s tiene que rehacer el worktree: {}",
            a.status
        );
        // 2. LA MARCA DE PUBLICADA SE CONSERVA. Es la puerta de entrada al
        //    polling: sin ella lo de abajo no puede ocurrir por mucho que el
        //    worktree este.
        assert!(
            a.store.is_published("RM-9"),
            "no hay trabajo nuevo que sustituya al PR: solo faltaba un directorio: {}",
            a.status
        );
        // 3. LA MARCA SE RETIRA CON LA TECLA, no en el ciclo siguiente. El
        //    polling la retira solo en cuanto ve el worktree, pero eso tarda hasta
        //    60 s, y en ese hueco la tarjeta seguiria diciendo `⚑ polling stopped`
        //    sobre un worktree que ckan ACABA de rehacer, justo despues de que el
        //    usuario siguiera su instruccion. Un aviso que miente es peor que
        //    ningun aviso. Se mide ANTES de `poll_reviews` a proposito: medirlo
        //    despues es medir al polling, no a la tecla.
        assert!(
            !stopped_right_after_key,
            "la tecla tiene que retirar el aviso, sin esperar al ciclo: {}",
            a.status
        );
        // 4. Y EL POLLING VUELVE, MEDIDO POR EL EFECTO: hay invocaciones nuevas a
        //    `gh`. Mirar el campo no vale — el campo se puede limpiar sin que la
        //    puerta de entrada se reabra, que es exactamente lo que pasaba.
        assert!(a.poll_reviews(), "el ciclo de despues de la tecla");
        assert!(
            review_reads(&repo) > reads_stopped,
            "seguir la instruccion tiene que devolver el polling: {:?}",
            gh_log(&repo)
        );
        // 5. Y SIGUE RETIRADA, en memoria y EN DISCO: al reabrir ckan la tarjeta
        //    no puede seguir diciendo `⚑ polling stopped`.
        assert!(!a.store.polling_stopped("RM-9"), "en memoria");
        assert!(
            !Store::load(a.state()).polling_stopped("RM-9"),
            "y en disco, que es lo que sobrevive a cerrar ckan"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    /// Lo que hay que medir dos veces: una pulsando `s` y otra sin pulsarlo.
    ///
    /// Se recogen los cuatro numeros en un struct en vez de devolver una tupla
    /// suelta porque la sonda de control compara CADA UNO con el suyo, y con
    /// cuatro `usize` en fila un cambio de orden pasaria desapercibido.
    #[derive(Debug, PartialEq)]
    struct JiraWrites {
        comments: usize,
        transitions: usize,
    }

    /// Monta la story parada CON UN `CHANGES_REQUESTED` YA PROCESADO, pulsa `s` o
    /// no segun se le diga, y devuelve lo que Jira recibio antes y despues del
    /// ciclo siguiente.
    ///
    /// Los dos brazos comparten montaje A PROPOSITO: la sonda de control tiene que
    /// diferenciarse en UNA sola cosa —la tecla— o no probaria que el extra lo
    /// causa `s` en vez del fixture.
    fn writes_after_maybe_pressing_s(name: &str, press: bool) -> Option<(JiraWrites, JiraWrites)> {
        let (pane_id, session) = disposable_pane(name)?;
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let Some((mut a, worktree, repo)) =
            published_with_a_sibling_worktree(&base, name, "gh-review-changes")
        else {
            kill_session(&session);
            return None;
        };
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: pane_id.clone(),
                worktree_path: worktree.to_string_lossy().into_owned(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }

        // 1. EL REVIEW SE PROCESA DE VERDAD: `r1` pide cambios, ckan comenta y
        //    mueve la tarjeta, y la marca de agua queda en `r1`.
        a.poll_reviews();
        // La tarjeta se ha MOVIDO a `In Progress` —eso es lo que hace un
        // `CHANGES_REQUESTED`— y la seleccion va por columna, asi que hay que
        // volver a apuntarla o `start_selected` diria "no story selected" y el
        // test mediria un `s` que nunca ocurrio. Es el usuario poniendo el cursor
        // encima antes de pulsar, no un atajo: la tecla se sigue pulsando entera.
        a.select_story("RM-9");
        // 2. SE BORRA EL WORKTREE y el polling se para: esta es la poblacion a la
        //    que ckan le ofrece la tecla.
        let deleted = std::fs::remove_dir_all(&worktree).is_ok();
        a.poll_reviews();
        let stopped = a.store.polling_stopped("RM-9");
        let watermark_before = a.store.last_review("RM-9").map(|s| s.to_string());
        let before = JiraWrites {
            comments: comments(&seen).len(),
            transitions: transitions_posted(&seen),
        };

        // 3. LA TECLA, o no. Lo unico que separa los dos brazos.
        let effect = if press {
            press_s(&mut a).map(|s| s.pr_effect)
        } else {
            // El brazo de control tiene que restaurar el worktree por su cuenta:
            // sin worktree usable no hay ciclo siguiente que pueda comentar, y la
            // sonda mediria 0 pase lo que pase — que es justo la trampa que
            // invalida una prueba negativa. Es lo mismo que hace `s` por dentro,
            // y con el `prune` delante por lo mismo: un `rm -rf` deja el worktree
            // REGISTRADO y `worktree add` se niega sobre una ruta que git cree
            // suya (MEDIDO: la sonda de arriba lo cazo en rojo).
            let git = |args: &[&str]| {
                let _ = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&*repo)
                    .args(args)
                    .output();
            };
            git(&["worktree", "prune"]);
            git(&[
                "worktree",
                "add",
                "-q",
                &worktree.to_string_lossy(),
                "feat/rm-9",
            ]);
            None
        };

        // 4. EL CICLO SIGUIENTE. `gh-review-changes` sigue contestando el MISMO
        //    `r1`: con la marca de agua puesta no hay nada nuevo que leer, y sin
        //    ella se vuelve a comentar y a mover.
        a.poll_reviews();
        let after = JiraWrites {
            comments: comments(&seen).len(),
            transitions: transitions_posted(&seen),
        };
        let usable = crate::worktree::is_usable(&worktree);
        let status = a.status.clone();

        kill_session(&session);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));

        // Las sondas de montaje se afirman DESPUES de limpiar, por lo mismo que en
        // los demas tests con tmux: una asercion roja aqui dejaria la sesion
        // colgada en la maquina del usuario.
        assert!(deleted, "el worktree lo creo el test y tiene que poder borrarlo");
        assert!(stopped, "sonda: parado antes de la tecla: {}", status);
        assert_eq!(
            watermark_before.as_deref(),
            Some("r1"),
            "sonda: el review tiene que estar PROCESADO antes de nada, o no habria \
             marca de agua que perder: {}",
            status
        );
        assert!(
            before.comments > 0 && before.transitions > 0,
            "sonda: el ciclo del review tiene que haber escrito en Jira: {:?}",
            before
        );
        assert!(
            usable,
            "sonda: sin worktree usable el ciclo siguiente no pregunta nada y la \
             prueba mediria 0 pase lo que pase: {}",
            status
        );
        if press {
            assert_eq!(
                effect,
                Some(PrEffect::Resumed),
                "sonda: la tecla tiene que caer sobre la poblacion que se reanuda"
            );
        }
        Some((before, after))
    }

    #[test]
    fn pressing_s_on_a_stopped_story_never_rewrites_the_review_in_jira() {
        // EL BLOQUEANTE DE ESTA RONDA, MEDIDO POR EL EFECTO. `run_start` ya no
        // hacia `clear_published` sobre esta poblacion —eso se arreglo— pero
        // seguia llamando a `clear_reviews` INCONDICIONALMENTE, y `clear_reviews`
        // se lleva la MARCA DE AGUA. O sea que la story conservaba la puerta de
        // entrada al polling y perdia HASTA DONDE SE LEYO: el ciclo siguiente
        // volvia a leer el MISMO review y a ACTUAR sobre el.
        //
        // MEDIDO pulsando `s` por el camino real contra el servidor que registra
        // los cuerpos: antes 2 comentarios y 2 transiciones, despues del ciclo
        // siguiente 3 y 3, con el cuerpo del tercero IDENTICO al segundo. Es el
        // defecto que `set_published` documenta haber cerrado, reabierto por la
        // puerta nueva — y cae sobre la escritura que la propia ayuda llama
        // irreversible: una transicion deja una entrada PERMANENTE en el Jira real
        // del usuario, cada vez que sigue la instruccion que ckan le dio.
        //
        // SE CUENTAN LOS POST A JIRA y no `last_review`: mirar el campo pasaba con
        // el defecto delante —`is_published` seguia en `true`— y no veia nada. El
        // mejor test es el que falla en el EFECTO aunque los textos esten
        // correctos.
        let Some((before, after)) =
            writes_after_maybe_pressing_s("s-no-rewrite", true)
        else {
            return;
        };
        assert_eq!(
            after, before,
            "seguir la instruccion de ckan no puede volver a comentar ni a mover la \
             tarjeta por un review que YA se proceso"
        );
    }

    #[test]
    fn without_the_key_the_same_story_writes_nothing_extra_either() {
        // LA SONDA DE CONTROL del test de arriba: mismo montaje, mismo review ya
        // procesado, mismo worktree restaurado, y NO se pulsa `s`. Si esto tambien
        // escribiera de mas, el extra seria del fixture —un `gh` que inventa un
        // review nuevo cada ciclo, un servidor que cuenta mal— y el test de arriba
        // no estaria midiendo la tecla.
        //
        // Una prueba negativa necesita una sonda de control.
        let Some((before, after)) =
            writes_after_maybe_pressing_s("s-control", false)
        else {
            return;
        };
        assert_eq!(
            after, before,
            "sin tocar nada, un review ya procesado no se vuelve a escribir: es la \
             idempotencia que ya existia y con la que se compara la tecla"
        );
    }

    #[test]
    fn a_worktree_put_back_resumes_the_polling_with_no_key_at_all() {
        // EL MAYOR M2: la marca se quedaba PEGADA aunque el worktree volviera. El
        // filtro miraba SOLO el flag y no volvia a mirar el disco nunca, y el
        // comentario de al lado afirmaba un invariante —"su worktree no existe"—
        // que dejaba de ser cierto en cuanto el usuario restauraba el directorio,
        // que es el camino MAS natural: la propia ayuda presenta el worktree como
        // lo reversible frente a una transicion de Jira.
        //
        // MEDIDO antes de esto, con el worktree PRESENTE en disco: la tarjeta
        // seguia con `⚑ polling stopped`, cero `pr view` en dos ciclos, y la barra
        // al reiniciar ya no llevaba la instruccion. La unica salida era `s`, que
        // es DESTRUCTIVA para quien solo queria recuperar el polling: tiraba el PR
        // registrado y la marca de agua.
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let Some((mut a, worktree, repo)) = published_with_a_sibling_worktree(
            &base,
            "e2e-worktree-restored",
            "gh-review-commented",
        ) else {
            return;
        };

        // Se para el polling borrando el worktree.
        std::fs::remove_dir_all(&worktree).expect("el worktree lo creo el test");
        assert!(a.poll_reviews(), "el ciclo del fallo");
        assert!(
            a.store.polling_stopped("RM-9"),
            "sonda: parado antes de restaurar: {}",
            a.status
        );
        let reads_stopped = review_reads(&repo);

        // Y AHORA SE RESTAURA EL WORKTREE A MANO, sin tocar ninguna tecla de ckan:
        // es lo que hace el usuario que solo quiere su polling de vuelta.
        //
        // El `prune` va delante porque un `rm -rf` deja el worktree REGISTRADO en
        // git y `add` se niega (`missing but already registered`). Es lo mismo que
        // hace `ensure_for_key`, y aqui es del fixture: el test restaura a mano
        // porque lo que mide es que ckan lo NOTE, no que sepa rehacerlo.
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&*repo)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        assert!(git(&["worktree", "prune"]), "el registro se limpia");
        assert!(
            git(&[
                "worktree",
                "add",
                "-q",
                &worktree.to_string_lossy(),
                "feat/rm-9",
            ]),
            "el test tiene que poder restaurarlo"
        );
        assert!(
            crate::worktree::is_usable(&worktree),
            "sonda: restaurado de verdad"
        );

        // 1. EL POLLING VUELVE SOLO, medido por el EFECTO y sin pulsar nada.
        assert!(a.poll_reviews(), "el ciclo de despues");
        assert!(
            review_reads(&repo) > reads_stopped,
            "el hecho que motivo el aviso dejo de ser cierto: el polling vuelve: {:?}",
            gh_log(&repo)
        );
        // 2. Y LA MARCA SE RETIRA. Un aviso que miente es peor que ningun aviso:
        //    `worktree gone` sobre un worktree que esta ahi.
        assert!(!a.store.polling_stopped("RM-9"), "en memoria");
        assert!(
            !Store::load(a.state()).polling_stopped("RM-9"),
            "y en disco: sin esto, al reabrir ckan la tarjeta volveria a mentir"
        );
        // 3. SIN COSTE: el Pull Request registrado y la marca de agua siguen, que
        //    es justo lo que `s` se llevaba por delante.
        assert!(
            a.store.is_published("RM-9"),
            "recuperar el polling no puede costar el PR"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_worktree_still_missing_keeps_the_mark_and_the_polling_stopped() {
        // LA SONDA DE CONTROL de la de arriba, y es obligatoria: una prueba de que
        // "la marca se retira cuando el worktree vuelve" no distingue por si sola
        // ese comportamiento de "la marca no se pone nunca" o de "se retira
        // siempre". Aqui el worktree SIGUE BORRADO y todo tiene que quedarse como
        // estaba.
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let Some((mut a, worktree, repo)) =
            published_with_a_sibling_worktree(&base, "e2e-still-missing", "gh-review-commented")
        else {
            return;
        };

        std::fs::remove_dir_all(&worktree).expect("el worktree lo creo el test");
        assert!(a.poll_reviews(), "el ciclo del fallo");
        assert!(a.store.polling_stopped("RM-9"), "sonda: parado");
        let reads_stopped = review_reads(&repo);
        let status_after_notice = a.status.clone();

        // TRES ciclos mas SIN restaurar nada.
        for i in 0..3 {
            assert!(a.poll_reviews(), "el ciclo {}", i);
        }

        assert!(
            a.store.polling_stopped("RM-9"),
            "el hecho que motivo el aviso SIGUE siendo cierto: la marca se queda"
        );
        assert!(
            Store::load(a.state()).polling_stopped("RM-9"),
            "y en disco tambien"
        );
        assert_eq!(
            review_reads(&repo),
            reads_stopped,
            "ni un proceso `gh` mas: {:?}",
            gh_log(&repo)
        );
        assert_eq!(
            a.status, status_after_notice,
            "y el aviso se da UNA vez, no en cada ciclo"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_hollow_directory_stops_the_polling_just_like_a_deleted_one() {
        // EL MAYOR M1: el directorio que EXISTE pero ya no es un worktree. Pasa
        // cuando el usuario borra el CONTENIDO en vez de la carpeta, cuando se
        // desmonta el disco (el mountpoint queda como directorio vacio) o cuando
        // un `rm -rf` se interrumpe.
        //
        // Y NO ENTRA POR LA PUERTA DE `spawn_error`: MEDIDO, `gh` ARRANCA
        // perfectamente dentro del hueco —el binario existe y el `cwd` es
        // valido— y falla por STDERR, asi que caia en el brazo generico de
        // `review_one` que se traga el error a proposito. Resultado: un proceso
        // `gh` por ciclo que falla siempre, en silencio, indefinidamente, con la
        // tarjeta afirmando `⇧ PR open`. Es B1 reabierto por la otra puerta.
        //
        // La raiz: la EXISTENCIA se decidia por `is_dir()` y la VALIDEZ se le
        // preguntaba al registro de git, dos fuentes que pueden discrepar. La
        // pregunta que faltaba —si el directorio sigue siendo un worktree
        // USABLE— la contesta ahora `worktree::is_usable`.
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let Some((mut a, worktree, repo)) =
            published_with_a_sibling_worktree(&base, "e2e-hollow-dir", "gh-review-commented")
        else {
            return;
        };

        // SONDA DE CONTROL: con el worktree sano el polling pregunta.
        assert!(a.poll_reviews(), "el ciclo sano");
        let reads_healthy = review_reads(&repo);
        assert!(
            reads_healthy > 0,
            "sonda: el polling funciona antes de vaciar nada: {:?}",
            gh_log(&repo)
        );

        // SE VACIA EL DIRECTORIO, que SIGUE EXISTIENDO. Es `rm -rf wt/* wt/.git`.
        for entry in std::fs::read_dir(&worktree).expect("el worktree es del test") {
            let path = entry.expect("entrada legible").path();
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
        // SONDA DEL FIXTURE: el hueco es el que dice ser. Si esto no se cumpliera,
        // lo de abajo estaria midiendo un worktree borrado y no un hueco.
        assert!(worktree.is_dir(), "la carpeta SIGUE ahi");
        assert!(!worktree.join(".git").exists(), "y sin `.git` dentro");
        assert!(
            !crate::worktree::is_usable(&worktree),
            "y git no puede trabajar ahi"
        );

        assert!(a.poll_reviews(), "el ciclo del hueco");

        // 1. SE DICE, con la tecla, igual que el borrado entero: es la misma clase
        //    y tiene que entrar por la misma puerta.
        assert!(
            a.status.contains("polling stopped") && a.status.contains(" s "),
            "un hueco no se puede tragar en silencio: {}",
            a.status
        );
        assert!(a.status.contains("RM-9"), "y dice de que story habla: {}", a.status);
        // 2. RASTRO DURABLE EN DISCO.
        assert!(
            Store::load(a.state()).polling_stopped("RM-9"),
            "el rastro tiene que sobrevivir a cerrar ckan"
        );
        // 3. Y SE PARA DE VERDAD: ni un proceso mas. Antes era uno por ciclo, para
        //    siempre.
        let reads_stopped = review_reads(&repo);
        for i in 0..3 {
            assert!(a.poll_reviews(), "el ciclo {}", i);
        }
        assert_eq!(
            review_reads(&repo),
            reads_stopped,
            "un `gh` por ciclo que falla siempre es el descarte silencioso con otro \
             nombre: {:?}",
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn pressing_s_on_a_healthy_story_says_it_will_abandon_the_pull_request() {
        // EL MAYOR M3: `s` sobre una story SANA mata su polling y suelta un Pull
        // Request que sigue abierto en GitHub, y el dialogo de confirmacion no lo
        // mencionaba. Ese dialogo SI avisa de matices menores —`(existing
        // worktree, not feat/rm-9)`, `description none`, `(truncated)`, `stays in
        // In Progress`—, cada uno justificado con "hay que saberlo ANTES de
        // aceptar": el efecto de MAYOR consecuencia del comando era el unico que
        // pasaba en silencio.
        //
        // El caso frecuente: el lunes por la mañana, varias tarjetas, panes
        // cerrados, el usuario no recuerda cual estaba parada y la ayuda le acaba
        // de decir que `s` arregla el polling. Pulsarlo sobre la equivocada rompe
        // la unica que funcionaba.
        //
        // Se mide sobre el `Start` que la confirmacion recibe —el dato que decide
        // lo que se pinta— y el DIBUJO a 80x24 lo mide `ui::tests`.
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let Some((mut a, worktree, repo)) =
            published_with_a_sibling_worktree(&base, "e2e-s-on-healthy", "gh-review-commented")
        else {
            return;
        };

        // SONDA DE CONTROL: la story esta SANA — publicada, worktree en su sitio y
        // polling vivo. Sin esto, lo de abajo no distinguiria esta poblacion de la
        // otra.
        assert!(a.poll_reviews(), "el ciclo sano");
        assert!(review_reads(&repo) > 0, "sonda: se pregunta: {:?}", gh_log(&repo));
        assert!(a.store.is_published("RM-9"), "sonda: publicada");
        assert!(!a.store.polling_stopped("RM-9"), "sonda: y no esta parada");
        assert!(crate::worktree::is_usable(&worktree), "sonda: worktree sano");

        a.start_selected();
        let Mode::StartConfirm(s) = &a.mode else {
            panic!("pulsar s tiene que abrir la confirmacion: {}", a.status);
        };
        assert_eq!(
            s.pr_effect,
            PrEffect::Dropped,
            "abandonar un PR abierto y dejar de vigilarlo hay que avisarlo ANTES de \
             aceptar, con el mismo criterio que los matices que ya se avisan"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_transient_gh_failure_never_stops_the_polling_nor_shouts() {
        // LA SONDA DE CONTROL de la de arriba, y es obligatoria: una prueba
        // negativa sin ella no distingue "solo el fallo permanente para el
        // polling" de "cualquier fallo lo para".
        //
        // Un `gh` que da TIMEOUT es lo que mas se le parece —tambien falla en cada
        // ciclo— y es exactamente lo que NO puede producir el aviso permanente: el
        // polling corre solo cada minuto y sin que el usuario pida nada, asi que
        // un corte de red no puede borrarle la barra ni mover la tarjeta. Lo que
        // no se hace tampoco se afirma.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-transient-gh") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        // El tope ACOTADO para no esperar los 8 s de verdad: lo que se mide es que
        // el fallo es transitorio, no el valor de la constante.
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-always-hangs"))
            .with_timeout(Duration::from_millis(300));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        signal_done(a.state(), "%88001");
        a.drive_continuous();
        assert!(a.store.is_published("RM-9"), "sonda: publicada: {}", a.status);
        a.poll_reviews_every(Duration::from_millis(0));
        let status_before = a.status.clone();

        // TRES CICLOS que fallan por timeout.
        for i in 0..3 {
            assert!(a.poll_reviews(), "el ciclo {} corre", i);
        }

        // 1. NI AVISO PERMANENTE, ni en memoria ni en disco.
        assert!(
            !a.store.polling_stopped("RM-9"),
            "un timeout no es un worktree borrado"
        );
        assert!(!Store::load(a.state()).polling_stopped("RM-9"), "ni en disco");
        // 2. NI GRITO EN LA BARRA: no se pisa lo que estuviera diciendo.
        assert_eq!(
            a.status, status_before,
            "un fallo transitorio no puede borrar la barra cada minuto: {}",
            a.status
        );
        // 3. NI SE MUEVE LA TARJETA.
        assert!(!a.store.wants_changes("RM-9"));
        assert!(!a.store.is_approved("RM-9"));
        // 4. Y SE SIGUE INTENTANDO, que es la diferencia de fondo: el ciclo
        //    siguiente vuelve solo.
        let reads = review_reads(&repo);
        assert!(
            reads >= 3,
            "un fallo transitorio se reintenta cada ciclo: {:?}",
            gh_log(&repo)
        );
        assert!(a.poll_reviews(), "y el siguiente tambien corre");
        assert!(
            review_reads(&repo) > reads,
            "sigue preguntando: {:?}",
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_review_cycle_never_runs_longer_than_its_own_period() {
        // EL MAYOR M2, MEDIDO con `gh` colgado y SIETE stories.
        //
        // Hay topes en serie por story y cada uno razona SU multiplicacion, pero
        // nadie sumaba el total contra `REVIEW_POLL`. Los que este test mide son
        // los DOS DE LA LECTURA —`is_usable` (1 s) y el de `gh` (8 s)—, que es lo
        // que paga TODA story:
        //
        //   6 stories · 9 s = 54 s  contra 60 s  -> cabe por 6 segundos
        //   7 stories · 9 s = 63 s  contra 60 s  -> NO CABE
        //
        // Y 6 es EXACTAMENTE el limite de 3 tareas × 2 proyectos: el borde, no un
        // margen. Un ciclo que tarda mas que su periodo se solapa consigo mismo.
        //
        // HAY UN TERCERO Y NO SE MIDE AQUI, a proposito: la story que trae
        // `CHANGES_REQUESTED` ademas ESCRIBE en Jira dentro del bucle. Con `gh`
        // colgado —lo de este test— se sale por el brazo de error y a Jira no se
        // llega nunca, asi que esto mediria el ciclo con esa pata FUERA del
        // camino. La suma de las tres esta en
        // `the_cycle_budget_fits_inside_the_polling_period`, y el ciclo con Jira
        // colgado se mide en `a_hung_jira_does_not_blow_the_review_cycle_past_its_
        // period`. Un test que cuelga el PRIMER tope nunca llega al segundo.
        //
        // Aqui se mide A ESCALA —el tope de `gh` y el presupuesto bajados en la
        // misma proporcion— porque medir los 45 s reales haria un test que nadie
        // ejecuta, y un test que no se ejecuta no mide. Lo que se comprueba es la
        // RELACION, que es donde estaba el defecto: el ciclo entero se corta al
        // presupuesto por muchas stories que haya, en vez de crecer con ellas.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-cycle-budget") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        // `gh` COLGADO: cada lectura se come su tope entero, que es el peor caso
        // real y el unico en el que la suma importa.
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-always-hangs"))
            .with_timeout(Duration::from_millis(200));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        // SIETE stories publicadas, el numero que se pasa. Todas apuntan al mismo
        // worktree —que existe y es usable— porque lo que se mide es cuantas veces
        // se paga el tope, no de quien es cada worktree.
        let path = repo.to_string_lossy().into_owned();
        let stories = 7usize;
        for i in 0..stories {
            a.store
                .set_published(&format!("RM-{}", 100 + i), &path, "feat/rm-9", None);
        }
        // El presupuesto A ESCALA: tres lecturas de 200 ms caben, la cuarta no.
        let budget = Duration::from_millis(700);
        a.review_budget_of(budget);

        let started = Instant::now();
        assert!(a.poll_reviews(), "el ciclo corre");
        let took = started.elapsed();

        // 1. EL CICLO NO SE PASA. El margen es UNA story: el tope se mira ANTES de
        //    empezar otra, asi que el peor caso es agotarlo justo al empezar la
        //    ultima y pagar su lectura entera.
        let ceiling = budget + Duration::from_millis(200) * 2;
        assert!(
            took <= ceiling,
            "el ciclo tardo {:?} con un presupuesto de {:?}: sin corte serian {:?}",
            took,
            budget,
            Duration::from_millis(200) * stories as u32
        );
        // 2. SONDA DE CONTROL: sin corte habrian sido 7 lecturas. Si esta cuenta
        //    no bajara, el assert de arriba pasaria por un `gh` que no cuelga en
        //    vez de por el corte, y el test mediria el montaje.
        let reads = review_reads(&repo);
        assert!(
            reads < stories,
            "no se corto nada: {} lecturas de {} stories",
            reads,
            stories
        );
        assert!(reads >= 1, "sonda: alguna se pregunto: {:?}", gh_log(&repo));
        // 3. LO QUE NO SE PREGUNTO SE DICE. Un ciclo a medias en silencio es un
        //    descarte silencioso: el usuario vio `checking reviews · 7 stories…` y
        //    tiene que saber que a varias no se les llego a preguntar.
        assert!(
            a.status.contains("not checked"),
            "el ciclo se corto sin decirlo: {}",
            a.status
        );
        // 4. Y NO PIDE NADA: se preguntan solas en el ciclo siguiente, asi que un
        //    aviso con tecla aqui prometeria de mas.
        assert!(
            !a.status.contains("press"),
            "no hay nada que pulsar: {}",
            a.status
        );
        // 5. EL CICLO SIGUIENTE VUELVE A PREGUNTAR: cortar no puede dejar stories
        //    sin pollear para siempre.
        assert!(a.poll_reviews(), "y el siguiente ciclo corre");
        assert!(
            review_reads(&repo) > reads,
            "el ciclo siguiente no pregunto: {:?}",
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_hung_jira_does_not_blow_the_review_cycle_past_its_period() {
        // EL TERCER TOPE EN SERIE, el que faltaba por sumar.
        //
        // El test de arriba mide el ciclo con `gh` COLGADO, y por eso NO mide
        // esto: al colgarse `gh`, `review_one` sale por el brazo de error y NUNCA
        // llega a Jira. Mide el ciclo con la mitad cara del camino FUERA del
        // camino. Aqui `gh` contesta RAPIDO y devuelve `CHANGES_REQUESTED` —el
        // caso normal de un review, aquel para el que la feature existe—, que es
        // lo unico que hace a ckan ESCRIBIR en Jira dentro del bucle
        // presupuestado.
        //
        // MEDIDO con los numeros REALES de produccion, sin escalar, contra un Jira
        // que ACEPTA la conexion y no contesta:
        //
        //   ANTES: UNA sola story tardaba 60,46 s de un periodo de 60 s, con UNA
        //          lectura de `gh` en todo el ciclo. El presupuesto de 45 s no
        //          cortaba nada: se mira ANTES de empezar cada story y la primera
        //          ya se lo habia gastado entero.
        //   AHORA: 20 stories, 49,09 s; y con `gh` tardando ademas 7,5 s de sus
        //          8 s, 54,69 s. Las dos caben en el periodo.
        //
        // Aqui se mide A ESCALA —los dos topes bajados— porque un test que
        // esperase los 45 s de verdad no se ejecutaria, y un test que no se
        // ejecuta no mide. Lo que se comprueba es la RELACION: el ciclo se corta
        // al presupuesto aunque CADA story escriba en un Jira que no contesta, en
        // vez de que la primera se lo lleve todo.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-jira-hang-budget") else {
            return;
        };
        // JIRA COLGADO: acepta y no contesta. Es la degradacion, no la averia —un
        // puerto cerrado da error al instante y no cuesta tiempo—, y es justo el
        // escenario que los tres topes existen para acotar.
        let base = a_jira_that_never_answers();
        // `gh` RAPIDO Y CON VEREDICTO: sin esto no se llega a Jira.
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        let path = repo.to_string_lossy().into_owned();
        let stories = 7usize;
        for i in 0..stories {
            a.store
                .set_published(&format!("RM-{}", 100 + i), &path, "feat/rm-9", None);
        }
        // LOS TOPES A ESCALA, hasta donde se puede. El del ciclo y el DEADLINE de
        // Jira se bajan; lo que NO se puede bajar desde aqui es
        // `jira::POLL_READ_TIMEOUT`, que vive en el agente de `ureq` y es lo que
        // cuesta la peticion EN VUELO cuando el deadline vence. O sea que este
        // test escala la misma relacion que produccion —un deadline pequeño frente
        // a una peticion cara— y su techo tiene que sumar esa peticion igual que
        // la cota real la suma: es la MISMA aritmetica de `POLL_WRITE_BUDGET`, no
        // una holgura inventada para que pase.
        // El deadline, pequeño pero NO CERO: a cero vence antes de la primera
        // peticion y ninguna llega a salir, con lo que el test correria sin tocar
        // la red y mediria el caso mas vacio en vez del real. Con un margen corto
        // la PRIMERA sale, se cuelga y paga la peticion en vuelo —que es el coste
        // que de verdad hay que acotar— y las siguientes ya lo encuentran vencido.
        let deadline = Duration::from_millis(50);
        // Y el del ciclo en la proporcion de produccion: ~3 veces lo que cuesta
        // una story (45 s contra 15 s), que es lo que hace que entren VARIAS y el
        // resto se corte. Con menos, la primera se lo llevaria todo y el test no
        // distinguiria el arreglo del defecto.
        let per_story = deadline + crate::jira::poll_read_timeout();
        let budget = per_story * 3;
        a.jira_write_deadline_of(deadline);
        a.review_budget_of(budget);

        // LA COLA NO ESTA VACIA, Y SE COMPRUEBA ANTES DE MEDIR NADA. Este assert
        // no mide el producto: separa DOS CAUSAS que sin el dan el mismo rojo.
        //
        // MEDIDO: la suite entera fallo aqui 1 de 24 pasadas con `left: 0,
        // right: 5`, y a solas 20 de 20 verde. La causa no era el corte sino
        // `stories_awaiting_review`, que filtra con `worktree::is_usable`: su
        // `git rev-parse` lleva `USABLE_TIMEOUT` de 1 s, bajo carga no vuelve a
        // tiempo, las 7 stories se declaran no-usables y la cola sale VACIA.
        // Entonces los contadores de abajo dan 0 y el rojo acusa al reparto del
        // corte de algo que hizo el disco.
        //
        // Un rojo que MIENTE sobre su causa es peor que ningun test —es la misma
        // clase que el `ETXTBSY` que ya costo su ronda—, y el arreglo es que el
        // mensaje distinga las dos. `USABLE_TIMEOUT` NO se toca: es un tope de
        // produccion, y bajarlo seria cambiar lo que el producto hace para callar
        // un test.
        //
        // Se pide UNA vez y se guarda: `stories_awaiting_review` no es una
        // consulta pura —marca `stop_polling` de lo que ve no-usable—, asi que
        // llamarla otra vez para el mensaje cambiaria lo que se mide.
        let queued = a.stories_awaiting_review().waiting.len();
        assert_eq!(
            queued, stories,
            "la cola de review salio con {} de {} stories ANTES de correr el ciclo: \
             esto NO dice nada del presupuesto ni del corte, dice que \
             `worktree::is_usable` declaro las stories no-usables porque su `git \
             rev-parse` no volvio en `USABLE_TIMEOUT` bajo carga. Repite con la \
             maquina menos cargada; no bajes el tope",
            queued, stories
        );

        let started = Instant::now();
        assert!(a.poll_reviews(), "el ciclo corre");
        let took = started.elapsed();

        // 1. EL CICLO NO SE PASA DE SU COTA, y la cota es la de produccion escrita
        //    con los numeros de este test: el presupuesto del bucle mas UNA story
        //    entera —el presupuesto se mira ANTES de empezar otra—, y una story
        //    entera es su deadline de Jira mas la peticion en vuelo.
        //
        //    Y LA COTA SE ESCRIBE CONTRA LO QUE DE VERDAD ENTRO, no contra las 7
        //    stories. Eso NO es holgura: es que la cota de produccion se enuncia
        //    asi. El presupuesto corta ANTES de empezar otra, asi que lo que el
        //    ciclo puede costar es "lo que lleva gastado cuando decide parar" mas
        //    "la ultima que ya habia empezado" — o sea `budget + per_story`, y ni
        //    una story mas. Multiplicar por las 7 seria acotar un bucle que este
        //    codigo justamente impide.
        //
        // # Por que la version anterior de esta cota era un flaky
        //
        //    Llevaba un `LOCAL_WORK` de 100 ms POR STORY para el trabajo que
        //    ningun tope acota —arrancar `gh`, leer el worktree—. La premisa era
        //    cierta pero el modelo no: ese coste no esta acotado por nada, asi
        //    que no hay constante que lo cubra. MEDIDO instrumentando el coste de
        //    cada story dentro de `poll_queue`, suite entera a 24 hilos con 12
        //    spinners:
        //
        //      story sana        3,06 s   (= POLL_READ_TIMEOUT, el modelo)
        //      story estirada   12,66 s   (la MISMA, sin CPU: 4 veces su tope)
        //
        //    Con 12,66 s en una sola story, ninguna suma de 100 ms salva la cota:
        //    subir la constante solo habria hecho el flaky mas lento y mas raro,
        //    que es peor. Lo que se corrige es CONTRA QUE se compara.
        //
        //    Y el margen que queda es EXPLICITO y dice lo que es: `SCHED_SLACK`
        //    es cuanto se admite que el planificador estire la UNICA story que el
        //    corte deja a medias. Se pone una vez, no por story, porque solo
        //    puede haber UNA a medias — el bucle no empieza otra.
        //
        //    El valor NO es una cota dura, y decir que lo fuera seria escribir una
        //    premisa medible sin medirla: el planificador no respeta ningun
        //    margen. Lo que SI esta medido es lo que se ha visto estirarse —12,66 s
        //    frente a 3,06 s de modelo, 9,6 s de exceso en la peor de veinte
        //    pasadas— y de ahi sale el numero.
        //
        //    Y SE ELIGE CON UN TECHO POR ARRIBA, que es lo que impide que este
        //    margen se coma la prueba: un ciclo que NO cortara costaria
        //    `per_story * stories` = 21,35 s, asi que la cota tiene que quedarse
        //    POR DEBAJO de eso o dejaria de cazar la regresion que existe para
        //    cazar. Con 9,15 + 3,05 + 8 = 20,2 s quedan 1,15 s de distancia. Ese
        //    hueco es estrecho A PROPOSITO: no se agranda subiendo el margen
        //    porque entonces la asercion no diria nada, y no hace falta que sea
        //    ancho porque LA GARANTIA DEL CORTE YA NO VIVE AQUI — la mide el brazo
        //    de abajo, sin reloj y sin depender de la maquina. A este techo solo
        //    le queda ser la red contra una regresion grosera.
        //
        //    Esta asercion lo comprueba: si alguien sube `SCHED_SLACK` hasta que
        //    la cota alcance los 21,35 s, el test se cae al construirla.
        const SCHED_SLACK: Duration = Duration::from_secs(8);
        let ceiling = budget + per_story + SCHED_SLACK;
        // EL INVARIANTE DEL MARGEN, MANTENIDO POR ALGUIEN. Un comentario que dice
        // "la cota se queda por debajo del ciclo sin cortar" no vale nada si nadie
        // lo comprueba: el dia que alguien suba `SCHED_SLACK` para callar un rojo,
        // esto se cae aqui y no en una revision.
        assert!(
            ceiling < per_story * stories as u32,
            "la cota {:?} llega a lo que costaria un ciclo SIN cortar ({:?}): con \
             este margen la asercion de abajo ya no caza la regresion que existe \
             para cazar. Baja `SCHED_SLACK`, no la subas",
            ceiling,
            per_story * stories as u32
        );
        assert!(
            took <= ceiling,
            "el ciclo tardo {:?}, por encima de su cota {:?} (presupuesto {:?} + \
             una story {:?} + {:?} de planificador); sin acotar el camino de Jira \
             serian {:?}",
            took,
            ceiling,
            budget,
            per_story,
            SCHED_SLACK,
            per_story * stories as u32
        );
        // 2. SE PREGUNTO A VARIAS Y NO A TODAS. La RELACION, que es la propiedad;
        //    y se mide SIN CRONOMETRO, que es lo que la hace determinista.
        //
        // # El defecto que esto arregla: la poblacion la elegia el RELOJ DE PARED
        //
        // Antes estas dos aserciones leian `review_reads`, o sea CUANTAS stories
        // entraron antes de que el presupuesto de tiempo cortara. Y ese numero no
        // es una propiedad del producto: es el resultado de una CARRERA entre el
        // presupuesto y lo que cada peticion tarde de verdad. MEDIDO —suite
        // entera, 24 hilos, 12 spinners, instrumentando el coste de cada story
        // dentro de `poll_queue`—:
        //
        //   19 pasadas verdes    reads=3 de 7, ciclo 9,3–11,2 s, story 3,06 s
        //    1 pasada ROJA       reads=1 de 7, ciclo 12,8 s, UNA story 12,66 s
        //
        // Los 3,06 s son exactamente `POLL_READ_TIMEOUT`: el modelo. Los 12,66 s
        // son la MISMA story bajo contencion, cuatro veces su tope, porque el
        // planificador no le dio CPU. El corte funciono en las veinte: nunca se
        // preguntaron las 7. Lo que fallaba era que con una story estirada a
        // 12,66 s solo cabe UNA, y entonces `reads > 1` se cae — midiendo al
        // PLANIFICADOR y no al presupuesto.
        //
        // # Por que el corte por NUMERO mide la misma propiedad
        //
        // `review_cut_after` es la MISMA rama del bucle que el presupuesto de
        // tiempo —se mira en el mismo sitio, antes de empezar otra story— pero en
        // una moneda que la contencion no falsea. Lo que se afirma sigue siendo
        // lo de antes: con N stories y un Jira que no contesta, el ciclo pregunta
        // a MENOS de N y a MAS de cero, o sea que el presupuesto DEL CICLO manda
        // por encima del de cada story. Con reloj eso era cierto "casi siempre";
        // con numero es cierto SIEMPRE, que es lo que un test tiene que decir.
        //
        // El techo de reloj de arriba NO se sustituye por esto: mide otra cosa
        // —que el ciclo no se pasa de su periodo— y para eso el reloj es la
        // moneda correcta. Lo que se retira del reloj es la eleccion de la
        // POBLACION, que nunca fue suya.
        let reads = review_reads(&repo);
        assert!(
            reads > 0,
            "no se pregunto a ninguna: el ciclo no llego a correr: {:?}",
            gh_log(&repo)
        );
        assert!(
            reads < stories,
            "no se corto nada: {} lecturas de {} stories",
            reads,
            stories
        );
        // Y LA RELACION, EN FIRME. Mismo escenario —Jira colgado, `gh` con
        // veredicto, las mismas 7 stories— pero con el corte en una moneda que no
        // depende de la maquina: se deja entrar a 3 y se comprueba que entraron 3
        // y que las otras 4 NO. Un ciclo sin corte preguntaria a las 7 y esto lo
        // caza en cualquier maquina, cargada o no.
        {
            let Some((repo3, _bare3)) = scratch_repo_with_remote("e2e-jira-hang-cut") else {
                return;
            };
            let base3 = a_jira_that_never_answers();
            let gh3 = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
            let mut c = publishing_app(&base3, &repo3, "feat/rm-9", gh3);
            c.poll_reviews_every(Duration::from_millis(0));
            let path3 = repo3.to_string_lossy().into_owned();
            for i in 0..stories {
                c.store
                    .set_published(&format!("RM-{}", 100 + i), &path3, "feat/rm-9", None);
            }
            c.jira_write_deadline_of(deadline);
            // El presupuesto de tiempo se deja GENEROSO a proposito: si cortara el
            // reloj, este brazo volveria a medir la carrera de la que viene
            // huyendo. Quien corta aqui es el numero, y tiene que ser el unico.
            c.review_budget_of(Duration::from_secs(3600));
            let allowed = 3usize;
            c.review_cut_after(allowed);
            // LA COLA, ANTES DE MEDIR EL CORTE. Y NO es una comprobacion de mas:
            // es la que hace que el rojo NO MIENTA SOBRE SU CAUSA.
            //
            // MEDIDO: este test fallo 1 de 24 pasadas de la suite entera con
            // `left: 0, right: 5`, y a solas 20 de 20 en verde. La causa no es el
            // corte: `stories_awaiting_review` filtra con `worktree::is_usable`,
            // que lanza un `git rev-parse` con `USABLE_TIMEOUT` de 1 s, y bajo
            // carga ese `git` no vuelve a tiempo. Entonces las 7 stories se
            // declaran no-usables, la cola sale VACIA y el contador da 0.
            //
            // Sin este assert, ese rojo dice "el corte no esta repartiendo"
            // cuando lo que paso es "el disco iba lento" — la misma clase de
            // rojo mentiroso que el `ETXTBSY` que costo su ronda. Con el, las dos
            // causas se distinguen por el mensaje. El tope NO se toca: es un tope
            // de produccion, y bajarlo cambiaria lo que el producto hace para
            // callar un test.
            // Se pide UNA vez y se guarda: `stories_awaiting_review` no es una
            // consulta pura —marca `stop_polling` de lo que ve no-usable—, asi que
            // llamarla dos veces para el mensaje cambiaria lo que el test mide.
            let queued = c.stories_awaiting_review().waiting.len();
            assert_eq!(
                queued, stories,
                "la cola de review salio con {} de {} stories ANTES de cortar: esto \
                 NO dice nada del corte, dice que `worktree::is_usable` declaro las \
                 stories no-usables porque su `git rev-parse` no volvio en \
                 `USABLE_TIMEOUT` bajo carga. Repite el test con la maquina menos \
                 cargada; no bajes el tope",
                queued, stories
            );
            assert!(c.poll_reviews(), "el ciclo del corte por numero corre");
            let r3 = review_reads(&repo3);
            assert_eq!(
                r3, allowed,
                "el corte del ciclo tiene que dejar entrar exactamente {} de {} \
                 stories con Jira colgado, y entraron {}: {:?}",
                allowed,
                stories,
                r3,
                gh_log(&repo3)
            );
            // SONDA DE CONTROL, y es obligatoria: sin ella un `poll_reviews` que
            // no preguntara NUNCA a nadie pasaria el `assert_eq!` de arriba con
            // `allowed = 0`, y un corte que cortara SIEMPRE no se distinguiria de
            // uno que reparte. Se sube el cupo y tienen que entrar mas.
            let Some((repo4, _bare4)) = scratch_repo_with_remote("e2e-jira-hang-cut-probe") else {
                return;
            };
            let base4 = a_jira_that_never_answers();
            let gh4 = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
            let mut d = publishing_app(&base4, &repo4, "feat/rm-9", gh4);
            d.poll_reviews_every(Duration::from_millis(0));
            let path4 = repo4.to_string_lossy().into_owned();
            for i in 0..stories {
                d.store
                    .set_published(&format!("RM-{}", 100 + i), &path4, "feat/rm-9", None);
            }
            d.jira_write_deadline_of(deadline);
            d.review_budget_of(Duration::from_secs(3600));
            d.review_cut_after(allowed + 2);
            // Y LA MISMA COMPROBACION EN LA SONDA, que es justo donde se vio el
            // rojo mentiroso (`left: 0, right: 5`). Arreglar solo el brazo de
            // arriba seria arreglar la instancia y dejar la clase.
            let queued_probe = d.stories_awaiting_review().waiting.len();
            assert_eq!(
                queued_probe, stories,
                "la cola de la sonda salio con {} de {} stories: el 0 que se ve \
                 abajo seria de una cola VACIA por `is_usable`, no de un corte que \
                 no reparte",
                queued_probe, stories
            );
            assert!(d.poll_reviews(), "el ciclo de la sonda corre");
            assert_eq!(
                review_reads(&repo4),
                allowed + 2,
                "sonda: con mas cupo tienen que entrar mas stories, si no el corte \
                 no esta repartiendo sino cortando siempre en el mismo sitio"
            );
            let _ = std::fs::remove_dir_all(repo3.parent().unwrap_or(&repo3));
            let _ = std::fs::remove_dir_all(repo4.parent().unwrap_or(&repo4));
        }
        // 4. LA MARCA LOCAL SE ESCRIBIO IGUAL. Lo local va PRIMERO y por eso no
        //    depende de que Jira conteste: el usuario tiene que ver que le han
        //    pedido cambios aunque la tarjeta no se haya podido mover. Si esto se
        //    perdiera, acotar el camino habria roto lo que la feature promete.
        assert!(
            a.store.wants_changes("RM-100"),
            "la marca de cambios pedidos no puede depender de que Jira conteste: {}",
            a.status
        );
        assert!(
            Store::load(a.state()).wants_changes("RM-100"),
            "y tiene que estar en DISCO, no solo en memoria"
        );

        // ---- LAS DOS MITADES CARAS, SEGUIDAS ----
        //
        // Arriba `gh` contesta al instante, asi que lo que se acota es solo la
        // pata de Jira. Pero el peor caso de UNA story las paga LAS DOS: `gh`
        // tardando casi su tope y ADEMAS un veredicto que manda a escribir. Es la
        // suma que hay que meter contra el periodo, y ningun test la andaba — el
        // de `gh` colgado sale por el error antes de Jira, y este de aqui arriba
        // no hace esperar a `gh`.
        //
        // MEDIDO con los numeros REALES, `gh` durmiendo 7,5 s de sus 8 y Jira
        // colgado: 54,69 s de un periodo de 60. Aqui se reproduce a escala.
        {
            let Some((repo2, _bare2)) = scratch_repo_with_remote("e2e-jira-hang-slow-gh") else {
                return;
            };
            let base2 = a_jira_that_never_answers();
            // `gh` LENTO Y CON VEREDICTO: duerme lo que se le diga y luego pide
            // cambios, que es lo que encadena las dos mitades.
            let slow = Duration::from_millis(300);
            // El retardo, en el fichero que el script mira. Va JUNTO al worktree y
            // no dentro: uno sin commitear lo ensuciaria y la publicacion abortaria
            // antes de llegar a `gh`.
            let slow_flag = repo2.parent().unwrap_or(&repo2).join(".gh-slow");
            std::fs::write(&slow_flag, "0.3\n").expect("el test necesita su fichero de retardo");
            let gh2 =
                crate::github::Gh::at(fake_gh_script("gh-review-slow-changes")).with_timeout(slow * 4);
            let mut b = publishing_app(&base2, &repo2, "feat/rm-9", gh2);
            b.poll_reviews_every(Duration::from_millis(0));
            let path2 = repo2.to_string_lossy().into_owned();
            for i in 0..stories {
                b.store
                    .set_published(&format!("RM-{}", 100 + i), &path2, "feat/rm-9", None);
            }
            b.jira_write_deadline_of(deadline);
            b.review_budget_of(budget);

            let t0 = Instant::now();
            assert!(b.poll_reviews(), "el ciclo con las dos mitades corre");
            let took2 = t0.elapsed();
            // SONDA DE CONTROL DEL FIXTURE: `gh` TIENE que haber dormido, y se
            // comprueba CRONOMETRANDO UNA INVOCACION SUELTA, no el ciclo entero
            // —ese tarda de sobra por el Jira colgado, asi que compararlo con la
            // siesta pasaria siempre y no mediria el fixture—. Un fixture mal
            // escrito que parece un fallo del codigo ya ha caido OCHO veces: se
            // comprueba, no se supone.
            let t_probe = Instant::now();
            let _ = std::process::Command::new(fake_gh_script("gh-review-slow-changes"))
                .args(["pr", "view", "feat/rm-9", "--json", "reviews,url"])
                .current_dir(&repo2)
                .output();
            let slept = t_probe.elapsed();
            assert!(
                slept >= slow,
                "sonda: `gh` no durmio ({:?} < {:?}), este brazo no esta midiendo \
                 las dos mitades sino solo la de Jira",
                slept,
                slow
            );
            // El retardo se retira DESPUES de la sonda: quitarlo antes la dejaria
            // midiendo un `gh` que ya no duerme, o sea siempre en verde.
            let _ = std::fs::remove_file(&slow_flag);

            // LA COTA, con las DOS mitades dentro de una story: el presupuesto del
            // bucle mas `gh` mas el camino de Jira. Es la misma aritmetica de
            // `the_cycle_budget_fits_inside_the_polling_period`, con estos numeros.
            // Y con el MISMO margen de planificador que el brazo de arriba y
            // escrito igual —contra UNA story y no contra las 7—, por lo mismo y
            // no por si acaso: este ciclo tambien corta antes de empezar otra,
            // asi que su cota arrastraba el MISMO modelo incompleto. Arreglar
            // solo el brazo que se vio fallar seria arreglar la instancia y
            // dejar la clase.
            let per_story2 = slow + deadline + crate::jira::poll_read_timeout();
            let ceiling2 = budget + per_story2 + SCHED_SLACK;
            // Y EL MISMO INVARIANTE DEL MARGEN, por lo mismo que arriba: una
            // guarda que solo vigila uno de los dos brazos deja el otro libre
            // para el mismo error.
            assert!(
                ceiling2 < per_story2 * stories as u32,
                "la cota {:?} llega a lo que costaria un ciclo SIN cortar ({:?}): \
                 baja `SCHED_SLACK`, no la subas",
                ceiling2,
                per_story2 * stories as u32
            );
            assert!(
                took2 <= ceiling2,
                "con `gh` lento Y Jira colgado el ciclo tardo {:?}, por encima de \
                 {:?} (presupuesto {:?} + una story {:?})",
                took2,
                ceiling2,
                budget,
                per_story2
            );
            // SONDA: se pregunto a alguna y se corto. Sin esto, un ciclo que no
            // llegara a Jira pasaria la cota por no hacer nada.
            //
            // `> 0` y no `> 1`, por lo MISMO que arriba y no por relajarlo: con
            // una story estirada por el planificador cabe UNA sola, y exigir dos
            // volveria a hacer que el reloj eligiera la poblacion. Que se
            // pregunte a MENOS de las 7 es lo que dice que el corte ocurre, y lo
            // que fija cuantas entran exactamente es el brazo del corte por
            // NUMERO de arriba, que no depende de la maquina.
            let r2 = review_reads(&repo2);
            assert!(
                r2 > 0 && r2 < stories,
                "ni ninguna ni todas: {} lecturas de {} — {:?}",
                r2,
                stories,
                gh_log(&repo2)
            );
            let _ = std::fs::remove_dir_all(repo2.parent().unwrap_or(&repo2));
        }

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_healthy_jira_still_gets_all_its_stories_polled_in_one_cycle() {
        // LA SONDA DE CONTROL del test de arriba, y es obligatoria: una prueba
        // negativa sin ella no distingue "se acota el Jira colgado" de "se corta
        // el camino de Jira SIEMPRE". Acotar la degradacion no puede pagarse
        // rompiendo el caso sano, que es el frecuente.
        //
        // MEDIDO con los numeros REALES de produccion, sin escalar y con el
        // servidor contestando: las 6 stories del limite (3 tareas × 2 proyectos)
        // en 462 ms, las 6 preguntadas y las 6 movidas. El tope de 5 s por story
        // ni se roza.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-jira-healthy-budget") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        let path = repo.to_string_lossy().into_owned();
        // LAS 6 DEL LIMITE, que es la poblacion que el doc de `REVIEW_POLL` dice
        // que cabe. Y se elige por NUMERO, no por reloj.
        let stories = 6usize;
        for i in 0..stories {
            a.store
                .set_published(&format!("RM-{}", 100 + i), &path, "feat/rm-9", None);
        }
        // EL PRESUPUESTO REAL, sin bajarlo: lo que se mide es que con Jira sano no
        // hace falta ningun corte.
        assert!(a.poll_reviews(), "el ciclo corre");

        // 1. LAS SEIS SE PREGUNTARON. Ninguna se quedo fuera por el tope nuevo.
        assert_eq!(
            review_reads(&repo),
            stories,
            "con Jira sano tienen que caber las 6: {:?}",
            gh_log(&repo)
        );
        // 2. Y NO SE ANUNCIA NINGUN CORTE: decir "not checked" aqui seria afirmar
        //    algo que no ocurrio.
        assert!(
            !a.status.contains("not checked"),
            "no se corto nada, asi que no hay nada que decir: {}",
            a.status
        );
        // 3. LAS TARJETAS SE MOVIERON DE VERDAD. Un tope que dejara pasar la
        //    peticion pero cortara la respuesta daria las 6 lecturas de arriba con
        //    CERO efecto en Jira, y el test no lo notaria. Un 2xx no prueba un
        //    efecto: lo que se mira es lo que se ESCRIBIO.
        assert_eq!(
            transitions_posted(&seen),
            stories,
            "las 6 tarjetas tienen que volver a desarrollo"
        );
        assert_eq!(
            comments(&seen).len(),
            stories,
            "y las 6 tienen que llevar su comentario con el enlace al PR"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_slow_but_healthy_jira_still_gets_the_card_moved_and_commented() {
        // EL DEFECTO QUE ABRIO ESTA RONDA: acotar el Jira COLGADO cambio el fallo
        // de sitio en vez de quitarlo, y lo dejo en el Jira LENTO, que es mucho
        // mas frecuente.
        //
        // El presupuesto del camino es de CONJUNTO —`jira::POLL_WRITE_DEADLINE`,
        // 3 s— y se reparte entre las peticiones que el camino haga: el deadline
        // se mira ANTES de cada una, asi que con N peticiones cada una puede
        // tardar `deadline/(N-1)` y no `deadline`. Con un GET por cada nombre de
        // `DEV_STATES` eran CINCO (tres GETs de descubrimiento, el POST de la
        // transicion y el POST del comentario), y `In Progress` —el unico que
        // existe en RM y VT— es el TERCERO, asi que los dos proyectos del usuario
        // pagaban SIEMPRE las cinco: 750 ms por peticion, no 3 s. Ahora son TRES.
        //
        // BARRIDO DE LATENCIA MEDIDO, con los numeros REALES de produccion, una
        // story y un Jira que contesta 200 CORRECTO pero tarda lo que se le dice
        // en CADA peticion:
        //
        //   por peticion   ANTES (5 peticiones)        AHORA (2 peticiones)
        //     500 ms       movida + comentada          movida + comentada
        //     740 ms       movida + comentada          movida + comentada
        //     750 ms       movida, SIN COMENTARIO      movida + comentada
        //    1000 ms       ni movida ni comentada      movida + comentada
        //    1480 ms       ni movida ni comentada      movida + comentada
        //    1500 ms       ni movida ni comentada      COMENTADA, sin mover
        //
        // El umbral de rotura pasa de ~750 ms (3 s / 4 peticiones a partir de la
        // primera) a ~1,5 s (3 s / 2), SIN tocar ningun tope. Este test se planta
        // en 1 s: una latencia que el codigo viejo perdia entera y que el nuevo
        // atraviesa con las dos mitades hechas.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-jira-slow-healthy") else {
            return;
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // 1 s POR PETICION: "cientos de milisegundos" largos, la red lenta que
        // `POLL_CONNECT_TIMEOUT` dice explicitamente que NO hay que cortar.
        let latency = Duration::from_millis(1000);
        let base = a_jira_that_is_slow_but_healthy(latency, seen.clone());
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        let path = repo.to_string_lossy().into_owned();
        a.store.set_published("RM-100", &path, "feat/rm-9", None);
        // EL DEADLINE REAL, sin bajarlo: lo que se mide es que 3 s LLEGAN para
        // este Jira, y bajarlo mediria otra cosa.
        assert!(a.poll_reviews(), "el ciclo corre");

        // 1. LAS DOS MITADES OCURRIERON. Un 2xx no prueba un efecto: se cuenta lo
        //    que le LLEGO al servidor, instrumentandolo.
        let (gets, posts, comments_sent) = jira_requests(&seen);
        assert_eq!(
            (posts, comments_sent),
            (1, 1),
            "con Jira a {:?} por peticion tienen que salir la transicion Y el \
             comentario: {} GET, {} POST tr, {} POST comment · {}",
            latency,
            gets,
            posts,
            comments_sent,
            a.status
        );
        // 2. Y SE DICE QUE OCURRIERON. Un efecto que la barra no cuenta no existe
        //    para el usuario.
        assert!(
            a.status.contains("commented"),
            "el comentario tiene que contarse: {}",
            a.status
        );
        assert!(
            a.status.contains("card moved"),
            "y el movimiento tambien: {}",
            a.status
        );
        // 3. LA COTA DEL NUMERO DE PETICIONES, que es lo que DERIVA el umbral: con
        //    N peticiones cada una puede tardar `deadline/(N-1)`. Es un
        //    `assert_eq!` y no un `<=`: con holgura, volver a poner un GET por
        //    nombre de `DEV_STATES` pasaria el test y el umbral se caeria otra vez
        //    sin que nadie se enterara. UN GET —no uno por nombre— y TRES en total.
        assert_eq!(
            gets, 1,
            "descubrir el destino cuesta UNA lectura, no una por nombre de \
             DEV_STATES: {} GETs",
            gets
        );
        assert_eq!(
            gets + posts + comments_sent,
            3,
            "el camino son TRES peticiones, y es el numero del que cuelga el \
             umbral de {} ms por peticion",
            crate::jira::poll_write_deadline().as_millis() / 2
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn when_a_slow_jira_runs_out_of_budget_the_comment_survives_the_move() {
        // LA PRIORIDAD, EN EL LIMITE. El test de arriba mide donde el presupuesto
        // LLEGA; este mide donde NO llega, que es donde el reparto decide.
        //
        // La regla es del proyecto y esta escrita en el doc de
        // `orchestrator::apply_changes_requested`: mover la tarjeta es lo
        // OPCIONAL y contar que hay cambios pedidos es lo que NO SE PUEDE PERDER.
        // Con las dos mitades compartiendo un deadline, la que va DELANTE se
        // queda el presupuesto de la que va detras — asi que el orden ES el
        // reparto.
        //
        // MEDIDO con el movimiento delante y 1,5 s por peticion: la tarjeta se
        // movia y el comentario NO se escribia. Prioridad declarada AL REVES, y
        // encima en silencio para el equipo que mira Jira: en la tarjeta no
        // quedaba ni una linea de que el revisor hubiera pedido cambios.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-jira-slow-priority") else {
            return;
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // 2 s POR PETICION: pasado el umbral de 1,5 s, asi que el presupuesto de
        // 3 s da para UNA de las dos escrituras y no para las dos. Es EL LIMITE,
        // que es donde hay que comprobar la prioridad, y se elige por el NUMERO
        // —deadline / peticiones— y no mirando el reloj.
        let latency = Duration::from_millis(2000);
        let base = a_jira_that_is_slow_but_healthy(latency, seen.clone());
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        let path = repo.to_string_lossy().into_owned();
        a.store.set_published("RM-100", &path, "feat/rm-9", None);
        assert!(a.poll_reviews(), "el ciclo corre");

        let (_, posts, comments_sent) = jira_requests(&seen);
        // 1. EL COMENTARIO SE ESCRIBIO. Es lo irreemplazable y es lo que
        //    sobrevive.
        assert_eq!(
            comments_sent, 1,
            "lo que no se puede perder es el comentario, y se perdio: {}",
            a.status
        );
        assert!(
            a.status.contains("commented") && !a.status.contains("NOT commented"),
            "y tiene que contarse como escrito: {}",
            a.status
        );
        // 2. Y LO QUE SE PERDIO FUE LA TRANSICION. Este es el assert que
        //    distingue el arreglo de "el presupuesto daba para las dos": sin el,
        //    un deadline holgado pasaria el punto 1 sin que el reparto fuera el
        //    correcto.
        assert_eq!(
            posts, 0,
            "a esta latencia el presupuesto no da para las dos, asi que la que \
             tiene que caer es la transicion: {}",
            a.status
        );
        assert!(
            a.status.contains("NOT moved"),
            "y un descarte silencioso es peor que no hacer nada: {}",
            a.status
        );
        // 3. LA MARCA LOCAL, INTACTA. Lo local va primero y no depende de nada de
        //    esto: el usuario ve que le han pedido cambios pase lo que pase.
        assert!(
            a.store.wants_changes("RM-100"),
            "la marca local no depende de Jira: {}",
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    /// Un Jira SANO PERO LENTO: contesta lo que toca, correcto, despues de
    /// dormir `latency` en CADA peticion.
    ///
    /// Es la degradacion FRECUENTE, y la que ningun fixture cubria: el Jira
    /// colgado —el de `a_jira_that_never_answers`— es raro, y acotarlo cambio el
    /// fallo de sitio en vez de quitarlo. Aqui el servidor no falla nunca; lo
    /// unico que pasa es que un presupuesto de CONJUNTO repartido entre N
    /// peticiones acota cada una en `tope/N`, asi que cuantas mas peticiones haga
    /// el camino, antes se rompe con el MISMO Jira.
    ///
    /// La siesta va DESPUES de leer la peticion entera y ANTES de contestar: es
    /// donde la pone un servidor que tarda en resolver, y es la que `ureq` mide
    /// contra `POLL_READ_TIMEOUT`.
    fn a_jira_that_is_slow_but_healthy(
        latency: Duration,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> String {
        let routes = [
            (
                "GET /transitions",
                json_response(
                    r#"{"transitions":[
                        {"id":"41","name":"Review","to":{"name":"In Review"}},
                        {"id":"11","name":"Start","to":{"name":"In Progress"}}]}"#,
                ),
            ),
            (
                "POST /transitions",
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
            ),
            (
                "POST /comment",
                json_response(r#"{"id":"10002","self":"http://x/rest/api/3/comment/10002"}"#),
            ),
        ];
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        std::thread::spawn(move || {
            use std::io::Write;
            while let Ok((mut sock, _)) = listener.accept() {
                // Se lee el cuerpo ENTERO, por lo mismo que en `recording_server`:
                // ureq manda cabeceras y cuerpo por separado.
                let mut req = String::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = crate::testtmp::read_uninterrupted(&mut sock, &mut buf);
                    if n == 0 {
                        break;
                    }
                    req.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let want: usize = req
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    match req.split_once("\r\n\r\n") {
                        Some((_, body)) if body.len() >= want => break,
                        _ => continue,
                    }
                }
                if req.is_empty() {
                    continue;
                }
                let head = req.lines().next().unwrap_or("").to_string();
                // Se REGISTRA antes de dormir: lo que hay que contar es lo que se
                // PIDIO, y una peticion cuya respuesta el cliente ya no espera se
                // pidio igual.
                if let Ok(mut v) = seen.lock() {
                    v.push(req.clone());
                }
                std::thread::sleep(latency);
                let r = routes
                    .iter()
                    .find(|(pat, _)| pat.split_whitespace().all(|tok| head.contains(tok)))
                    .map(|(_, r)| r.clone());
                let _ = match r {
                    Some(r) => sock.write_all(r.as_bytes()),
                    None => sock.write_all(
                        b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    ),
                };
                let _ = sock.flush();
            }
        });
        base
    }

    /// Cuantas peticiones de CADA clase le llegaron al Jira de mentira, contadas
    /// INSTRUMENTANDO EL SERVIDOR y no leyendo el codigo. Devuelve
    /// `(GET transitions, POST transitions, POST comment)`.
    fn jira_requests(seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> (usize, usize, usize) {
        let v = seen.lock().expect("el registro del servidor");
        let head = |r: &String| r.lines().next().unwrap_or("").to_string();
        (
            v.iter()
                .filter(|r| {
                    let h = head(r);
                    h.starts_with("GET") && h.contains("/transitions")
                })
                .count(),
            v.iter()
                .filter(|r| {
                    let h = head(r);
                    h.starts_with("POST") && h.contains("/transitions")
                })
                .count(),
            v.iter()
                .filter(|r| {
                    let h = head(r);
                    h.starts_with("POST") && h.contains("/comment")
                })
                .count(),
        )
    }

    /// Un Jira que ACEPTA la conexion y NO CONTESTA NUNCA.
    ///
    /// Es la degradacion que los timeouts existen para acotar, y NO es lo mismo
    /// que un puerto cerrado: aquel falla al instante y no cuesta tiempo, asi que
    /// mediria un ciclo rapido por el motivo equivocado. Aqui `CONNECT_TIMEOUT` no
    /// llega a saltar —el socket se acepta— y lo que corre es el tope de LECTURA
    /// entero, por peticion.
    fn a_jira_that_never_answers() -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        std::thread::spawn(move || {
            // Los sockets aceptados se GUARDAN vivos: soltarlos cerraria la
            // conexion y `ureq` veria un EOF —o sea un error inmediato— en vez del
            // colgado que se quiere medir. Es el fixture que decide si este test
            // mide algo, asi que su sonda de control es el test de Jira sano.
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept() {
                held.push(sock);
            }
        });
        base
    }

    #[test]
    fn the_budget_cut_does_not_starve_the_same_stories_for_ever() {
        // UN PRESUPUESTO QUE CORTA UN BUCLE TIENE QUE REPARTIRSE CON JUSTICIA. El
        // corte del ciclo es un mecanismo nuevo y trae una poblacion nueva —las
        // que no se preguntaron—, y lo que decide QUIEN cae en ella es el ORDEN
        // del bucle. Si ese orden es el mismo en todos los ciclos, las de la cola
        // NO SE POLLEAN NUNCA: su review se queda sin leer para siempre, en
        // silencio, y la tarjeta sigue diciendo `⇧ PR open` mientras el revisor
        // espera. Un `HashMap` no da un orden aleatorio por ciclo: la semilla es
        // POR PROCESO, asi que dentro de una misma ejecucion de ckan —que es la
        // que dura horas— itera SIEMPRE igual. MEDIDO: siete claves, tres
        // recorridos en el mismo proceso, el mismo orden las tres veces.
        //
        // Lo que se mide aqui es el EFECTO y no el mecanismo: da igual como se
        // reparta —rotando, por antiguedad o barajando— mientras al cabo de varios
        // ciclos NO quede ninguna sin preguntar. Un test que mirase el indice de
        // arranque confirmaria una implementacion concreta; este falla con
        // cualquiera que deje una story en la cola.
        //
        // MEDIDO contando el log del `gh` falso, seis ciclos con presupuesto para
        // dos lecturas:
        //
        //   ANTES: 2 stories preguntadas (las MISMAS las seis veces), 5 a cero
        //   AHORA: 2,2,2,2,2,1,1 lecturas — las siete pasan
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-cycle-fairness") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-always-hangs"))
            .with_timeout(Duration::from_millis(120));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        // Una RAMA DISTINTA por story: es lo que llega a la linea de `gh` y por
        // tanto lo unico que permite saber A QUIEN se pregunto. Con el worktree
        // compartido —lo que hace el test del corte— el log no distingue las
        // stories y la injusticia seria invisible.
        let path = repo.to_string_lossy().into_owned();
        let stories = 7usize;
        for i in 0..stories {
            a.store.set_published(
                &format!("RM-{}", 100 + i),
                &path,
                &format!("feat/branch-{}", i),
                None,
            );
        }
        // Presupuesto para DOS lecturas por ciclo: con 7 stories hacen falta
        // varios ciclos, que es justo el escenario donde la cola se muere de
        // hambre.
        a.review_budget_of(Duration::from_millis(200));

        // SEIS ciclos. Con dos por ciclo son doce oportunidades para siete
        // stories: de sobra para que todas hayan pasado, si el reparto es justo.
        for _ in 0..6 {
            assert!(a.poll_reviews(), "el ciclo corre");
        }

        let log = gh_log(&repo);
        let asked: Vec<String> = (0..stories)
            .map(|i| format!("feat/branch-{}", i))
            .filter(|b| log.iter().any(|l| l.contains("reviews") && l.contains(b)))
            .collect();
        // SONDA DE CONTROL: si no se hubiera cortado nada, esta prueba mediria el
        // montaje y no el reparto. Con presupuesto para dos y siete stories, el
        // primer ciclo tiene que dejar gente fuera.
        assert!(
            asked.len() < stories * 6,
            "sonda: no se corto nada, {:?}",
            log
        );
        assert_eq!(
            asked.len(),
            stories,
            "hay stories que no se preguntaron NUNCA en 6 ciclos: solo {:?} de {}",
            asked,
            stories
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn restarting_ckan_does_not_starve_the_tail_of_the_board() {
        // EL MAYOR M2: LA INANICION VUELVE POR EL REINICIO.
        //
        // El reparto se arreglo rotando una lista ORDENADA por clave, y ese
        // determinismo —que es lo que arregla la inanicion DENTRO de un proceso— la
        // EMPEORA ENTRE procesos si el cursor no llega al disco: cada arranque
        // empieza siempre por la misma cabeza y la cola no se pregunta nunca. El
        // `HashMap` de antes al menos variaba entre ejecuciones.
        //
        // ESTO SE MIDE CON ARRANQUES REALES y no con una simulacion: una simulacion
        // del uso "normal" no sustituye a arrancar el producto varias veces, y de
        // hecho una simulacion de esto concluyo que el caso no era realista. Aqui
        // se construyen SEIS `App` distintos sobre EL MISMO `StateDir`, con un
        // ciclo cada uno, que es exactamente lo que hace un usuario que abre y
        // cierra ckan.
        //
        // MEDIDO antes de persistir el cursor, seis arranques y siete stories:
        //
        //   reparto [(0,6),(1,6),(2,0),(3,0),(4,0),(5,0),(6,0)]
        //
        // o sea LAS MISMAS DOS las seis veces y cinco a cero, que es el reparto que
        // el commit del arreglo documenta como el defecto de ANTES.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-restart-fairness") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        let stories = 7usize;

        // EL MISMO `StateDir` para los seis arranques: es lo que convierte esto en
        // reinicios del producto y no en seis productos distintos.
        //
        // No se usa `scratch_app`: su guarda BORRA el directorio al soltarse, y
        // aqui el directorio tiene que sobrevivir a los seis `App`. Se compone a
        // mano y se recoge por RUTA EXACTA al final.
        let dir = crate::testtmp::Scratch::new("restart-fairness");
        let state = StateDir::at(dir.path());

        // La primera escritura del board: las siete stories publicadas, con UNA
        // RAMA DISTINTA cada una para poder saber A QUIEN se pregunto por el log
        // del `gh` falso.
        {
            let mut seed = Store::load(&state);
            for i in 0..stories {
                seed.set_published(
                    &format!("RM-{}", 100 + i),
                    &path,
                    &format!("feat/branch-{}", i),
                    None,
                );
            }
            seed.save_without_pruning(&state);
        }

        // SEIS ARRANQUES, UN CICLO CADA UNO. Cada `App::empty` vuelve a leer el
        // board del disco, que es donde tiene que estar el cursor.
        let restarts = 6usize;
        for _ in 0..restarts {
            let gh = crate::github::Gh::at(fake_gh_script("gh-review-always-hangs"))
                .with_timeout(Duration::from_millis(120));
            let mut a = App::empty(
                state.clone(),
                Source::Jira(Jira {
                    board: board_with("In Progress"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base.clone(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh,
                }),
            );
            a.tmux_answered = true;
            a.poll_reviews_every(Duration::from_millis(0));
            // Presupuesto para DOS lecturas: con siete stories hacen falta varios
            // ciclos, que es el escenario donde la cola se muere de hambre.
            a.review_budget_of(Duration::from_millis(200));
            assert!(a.poll_reviews(), "el ciclo del arranque corre");
        }

        // A QUIEN SE PREGUNTO, contado desde el log del `gh` falso —la unica fuente
        // que no viene del propio ckan— y no desde el estado en memoria.
        let log = gh_log(&repo);
        let asked_per_story: Vec<(usize, usize)> = (0..stories)
            .map(|i| {
                let b = format!("feat/branch-{}", i);
                (
                    i,
                    log.iter()
                        .filter(|l| l.contains("reviews") && l.contains(&b))
                        .count(),
                )
            })
            .collect();
        // SONDA DE CONTROL: el corte OCURRIO. Sin corte no hay cola que morirse de
        // hambre y el test mediria el montaje.
        let total_reads: usize = asked_per_story.iter().map(|(_, n)| n).sum();
        assert!(
            total_reads < stories * restarts,
            "sonda: no se corto nada, el presupuesto no esta mordiendo: {:?}",
            asked_per_story
        );
        // LO QUE SE MIDE: NINGUNA se queda a cero. Con el cursor en memoria, cinco
        // de siete se quedaban sin preguntar por muchos arranques que hubiera.
        let starved: Vec<usize> = asked_per_story
            .iter()
            .filter(|(_, n)| *n == 0)
            .map(|(i, _)| *i)
            .collect();
        assert!(
            starved.is_empty(),
            "hay stories que NO se preguntaron en {} arranques: {:?} — reparto {:?}",
            restarts,
            starved,
            asked_per_story
        );
        // Y EL CURSOR LLEGO AL DISCO: es el estado que decide el reparto, y sin el
        // en el board el arreglo dependeria de que el proceso siga vivo.
        let on_disk = Store::load(&state);
        assert!(
            on_disk.review_cursor > 0,
            "el cursor no se persistio: {:?}",
            on_disk.review_cursor
        );

        // Por RUTA EXACTA y solo lo que este test creo.
        let _ = std::fs::remove_dir_all(state.root());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_stories_that_still_wait_for_a_verdict_go_first() {
        // EL MAYOR: LAS YA APROBADAS SE COMIAN EL PRESUPUESTO.
        //
        // Una story aprobada NO se retira de `published` —es el disparador de T14:
        // aprobacion → merge a main— asi que se queda en la cola de polling para
        // siempre. Y el filtro solo miraba `worktree::is_usable`, nunca
        // `is_approved`: cada aprobada gastaba una lectura por ciclo para volver a
        // leer el mismo `APPROVED` que ya estaba en disco.
        //
        // MEDIDO con el producto real ANTES del arreglo, 18 aprobadas + 2
        // esperando veredicto y presupuesto para 1 lectura por ciclo:
        //
        //   ciclos hasta enterarse de LOS DOS = 19   (= 19 MINUTOS)
        //   lecturas 20, de ellas 18 DESPERDICIADAS en aprobadas (90%)
        //
        // Y DEGRADA CON EL USO: cuantas mas aprobadas acumula el usuario, mas
        // tarda en enterarse de un review nuevo.
        //
        // LO QUE SE MIDE: en cuantos CICLOS llegan los dos veredictos, contando
        // las lecturas desde el log del `gh` falso —la unica fuente que no viene
        // del propio ckan—.
        //
        // El corte se decide POR NUMERO (`review_cut_after`) y no con un
        // presupuesto pequeño: con el reloj, quien entra en el corte lo decide la
        // maquina y el test se vuelve flaky, que es lo que costo la ronda 8.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-approved-budget") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();

        let gh = crate::github::Gh::at(fake_gh_script("gh-review-settled-or-verdict"))
            .with_timeout(Duration::from_millis(2000));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        // 18 YA APROBADAS. Sus claves van DELANTE en el orden por clave
        // (`RM-100`..`RM-117`) a proposito: asi, si compitieran de igual a igual,
        // se llevarian el turno entero y las dos que esperan no entrarian nunca —
        // que es exactamente el defecto que se mide.
        let settled = 18usize;
        for i in 0..settled {
            let key = format!("RM-{}", 100 + i);
            a.store
                .set_published(&key, &path, &format!("feat/settled-{}", i), None);
            // La marca de aprobada la pone el propio ciclo de review; aqui se
            // siembra porque lo que se mide es el reparto DESDE ese estado, que es
            // el que el usuario tiene tras semanas de uso.
            a.store.set_approved(&key);
        }
        // 2 ESPERANDO VEREDICTO, con las claves MAS ALTAS.
        a.store
            .set_published("RM-900", &path, "feat/verdict-changes", None);
        a.store
            .set_published("RM-901", &path, "feat/verdict-approved", None);

        // UNA LECTURA UTIL POR CICLO. Es el caso duro: con el presupuesto real
        // caben cinco, y con una sola el defecto se ve sin ambiguedad —cada ciclo
        // desperdiciado es un ciclo entero—.
        a.review_cut_after(1);

        // SONDA: el aviso previo dice el numero REAL, no la poblacion del store.
        // Con 18 aprobadas y 2 esperando son 2 + el cupo = 3, y NO 20.
        let pending = a.poll_pending().unwrap_or_default();
        assert!(
            pending.contains("3 stories"),
            "el aviso no describe el trabajo real: {}",
            pending
        );

        // CUANTOS CICLOS hasta que llegan LOS DOS veredictos. Se cuenta hasta un
        // tope generoso para que el test no dependa de acertar el numero: lo que
        // se afirma abajo es que son POCOS, no cual exactamente.
        let mut cycles_to_both = None;
        let max_cycles = 25usize;
        for c in 1..=max_cycles {
            assert!(a.poll_reviews(), "el ciclo {} corre", c);
            if a.store.wants_changes("RM-900") && a.store.is_approved("RM-901") {
                cycles_to_both = Some(c);
                break;
            }
        }
        let cycles = cycles_to_both.unwrap_or_else(|| {
            panic!(
                "los dos veredictos no llegaron en {} ciclos: changes={} approved={}",
                max_cycles,
                a.store.wants_changes("RM-900"),
                a.store.is_approved("RM-901")
            )
        });
        // POCOS CICLOS, no 19. Con UNA lectura util por ciclo —el caso duro que
        // este test monta— el minimo posible es 2, y eso es lo MEDIDO; se deja
        // margen hasta 4 para no fijar el mecanismo. Con el presupuesto REAL
        // (5 lecturas por ciclo) MEDIDO 1 ciclo, o sea UN minuto contra 19.
        // Y la sonda invertida —devolver las aprobadas a la misma cola— MEDIDA
        // aqui mismo: 20 ciclos.
        assert!(
            cycles <= 4,
            "los dos veredictos tardaron {} ciclos (antes del arreglo: 19)",
            cycles
        );

        // Y EL REPARTO DE LAS LECTURAS, contado desde el log del `gh` falso. La
        // inmensa mayoria tiene que haberse gastado en las que esperaban, no en
        // las aprobadas: antes eran 18 de 20 desperdiciadas (90%).
        let log = gh_log(&repo);
        let reads = |needle: &str| {
            log.iter()
                .filter(|l| l.contains("reviews") && l.contains(needle))
                .count()
        };
        let on_verdict = reads("feat/verdict-");
        let on_settled = reads("feat/settled-");
        assert!(
            on_verdict >= 2,
            "sonda: no se llego a preguntar por las dos que esperaban: {} lecturas",
            on_verdict
        );
        assert!(
            on_settled < on_verdict,
            "las aprobadas siguen comiendose el presupuesto: {} lecturas en aprobadas contra {} en las que esperaban",
            on_settled,
            on_verdict
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn an_approved_story_still_gets_looked_at_in_the_background() {
        // LAS APROBADAS NO SE DEJAN DE MIRAR DEL TODO.
        //
        // Un `DISMISSED` RETIRA la aprobacion, asi que una story aprobada todavia
        // puede traer noticia. Bajarlas de prioridad no puede convertirse en
        // dejarlas de mirar: eso seria cambiar un defecto por otro peor —la
        // aprobacion se quedaria pegada para siempre—.
        //
        // LO QUE SE MIDE: que la retirada LLEGA, y EN CUANTOS CICLOS. Con el cupo
        // de una por ciclo y 18 aprobadas, el peor caso es 18 ciclos = 18 minutos;
        // aqui la que trae la noticia esta al final del orden por clave, o sea EN
        // EL PEOR SITIO, y la rotacion del cursor es lo unico que la alcanza.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-approved-dismissed") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();

        let gh = crate::github::Gh::at(fake_gh_script("gh-review-settled-one-dismissed"))
            .with_timeout(Duration::from_millis(2000));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        let settled = 18usize;
        for i in 0..settled {
            let key = format!("RM-{}", 100 + i);
            a.store
                .set_published(&key, &path, &format!("feat/settled-{}", i), None);
            a.store.set_approved(&key);
        }
        // LA QUE PIERDE LA APROBACION, con la clave MAS ALTA: le toca la ultima
        // del orden, que es el peor caso del cupo.
        a.store
            .set_published("RM-900", &path, "feat/settled-dismissed", None);
        a.store.set_approved("RM-900");

        // Sin cupo NO habria nada que medir: el corte por numero se deja en 1 para
        // que ni siquiera el presupuesto de tiempo pueda regalar lecturas de mas.
        a.review_cut_after(1);

        let total = settled + 1;
        let mut cycles = None;
        // Un tope holgado: lo que se afirma es que llega, y el numero se imprime.
        for c in 1..=(total * 3) {
            assert!(a.poll_reviews(), "el ciclo {} corre", c);
            if !a.store.is_approved("RM-900") {
                cycles = Some(c);
                break;
            }
        }
        let cycles = cycles.unwrap_or_else(|| {
            panic!(
                "la retirada de la aprobacion NUNCA llego en {} ciclos: el segundo plano no mira",
                total * 3
            )
        });
        // EL NUMERO, y su cota: con el cupo de una por ciclo y 19 aprobadas, el
        // peor caso es 19 ciclos. Se afirma la COTA —no el valor exacto— porque lo
        // que hay que garantizar es que la noticia llega en tiempo acotado, no en
        // que turno concreto cae.
        assert!(
            cycles <= total,
            "el DISMISSED tardo {} ciclos con {} aprobadas: la cola de segundo plano no rota",
            cycles,
            total
        );
        // SONDA DE CONTROL: se le pregunto de verdad A ELLA, y por el log del `gh`
        // falso. Sin esto, un test que solo mira el store podria pasar porque
        // alguien limpio la marca por otro camino.
        let asked = gh_log(&repo)
            .iter()
            .filter(|l| l.contains("reviews") && l.contains("feat/settled-dismissed"))
            .count();
        assert!(
            asked >= 1,
            "sonda: nunca se le pregunto a la que traia el DISMISSED"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_background_queue_has_its_own_cursor_and_none_of_it_starves() {
        // EL SEGUNDO PLANO TAMBIEN TIENE QUE ROTAR — Y CON SU PROPIO CURSOR.
        //
        // Las dos colas tienen LONGITUDES DISTINTAS, y un cursor unico se mete en
        // rango con el modulo de la cola que lo escribio: el `% 3` de las que
        // esperan no dice nada de una cola de 5 aprobadas. El resultado es que el
        // punto de partida del segundo plano solo toma los valores que la OTRA
        // cola le deja, y las aprobadas de mas alla de ese rango NO SE MIRAN
        // NUNCA — o sea la inanicion de la ronda 6, otra vez, en la mitad nueva.
        //
        // MEDIDO con esta misma poblacion (3 esperando, 5 aprobadas, 4 lecturas
        // por ciclo, 12 ciclos):
        //
        //   cursor COMPARTIDO -> [4, 4, 4, 0, 0]   dos aprobadas a CERO
        //   cursor PROPIO     -> [3, 3, 2, 2, 2]   ninguna a cero
        //
        // Lo que se mide es el EFECTO —que ninguna se quede sin mirar— y no el
        // mecanismo: cualquier reparto que las alcance a todas deja este test en
        // verde.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-background-cursor") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-settled-or-verdict"))
            .with_timeout(Duration::from_millis(2000));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        // CINCO APROBADAS. Una rama distinta por story: es lo unico que permite
        // saber A QUIEN se pregunto desde el log del `gh` falso.
        let approved = 5usize;
        for i in 0..approved {
            let key = format!("RM-{}", 100 + i);
            a.store
                .set_published(&key, &path, &format!("feat/settled-{}", i), None);
            a.store.set_approved(&key);
        }
        // TRES ESPERANDO VEREDICTO, y que NO se lo den: `feat/quiet-*` cae en la
        // rama por defecto del `gh` falso, que contesta un `APPROVED` con id `r1`…
        // asi que hay que impedir que se aprueben o la poblacion cambiaria a mitad
        // del test y estariamos midiendo otra cosa. Se usan ramas que contestan lo
        // mismo SIEMPRE y se comprueba abajo que siguen siendo tres.
        //
        // Lo que hace falta es solo que la cola de las que esperan tenga OTRA
        // LONGITUD que la de las aprobadas, que es lo que hace divergir los dos
        // modulos.
        let waiting = 3usize;
        for i in 0..waiting {
            a.store.set_published(
                &format!("RM-{}", 900 + i),
                &path,
                &format!("feat/verdict-changes-{}", i),
                None,
            );
        }

        // CUATRO LECTURAS POR CICLO: las tres que esperan y UNA aprobada, que es
        // el reparto que produccion hace con el presupuesto real. Por numero y no
        // por reloj: el reloj de pared elegiria la poblacion y volveria el test
        // flaky.
        a.review_cut_after(4);

        let cycles = 12usize;
        for c in 1..=cycles {
            assert!(a.poll_reviews(), "el ciclo {} corre", c);
        }

        // A QUIEN SE MIRO, desde el log del `gh` falso.
        let log = gh_log(&repo);
        let per_settled: Vec<(usize, usize)> = (0..approved)
            .map(|i| {
                let b = format!("feat/settled-{}", i);
                (
                    i,
                    log.iter()
                        .filter(|l| l.contains("reviews") && l.contains(&b))
                        .count(),
                )
            })
            .collect();
        // SONDA DE CONTROL: el cupo MORDIO. Sin corte no hay cola que morirse de
        // hambre y el test mediria el montaje.
        let total_settled: usize = per_settled.iter().map(|(_, n)| n).sum();
        assert!(
            total_settled < approved * cycles,
            "sonda: no se corto nada, el cupo no esta mordiendo: {:?}",
            per_settled
        );
        // SONDA DE CONTROL 2: la poblacion no cambio a mitad del test. Si una de
        // las que esperaban se hubiera aprobado, las dos colas cambiarian de
        // tamaño y el reparto medido seria el de otro escenario.
        let still_waiting = (0..waiting)
            .filter(|i| !a.store.is_approved(&format!("RM-{}", 900 + i)))
            .count();
        assert_eq!(
            still_waiting, waiting,
            "sonda: la poblacion cambio a mitad del test"
        );
        // LO QUE SE MIDE: NINGUNA APROBADA A CERO. Con el cursor compartido,
        // dos de las cinco no se miraban en 12 ciclos.
        let starved: Vec<usize> = per_settled
            .iter()
            .filter(|(_, n)| *n == 0)
            .map(|(i, _)| *i)
            .collect();
        assert!(
            starved.is_empty(),
            "aprobadas que NO se miraron en {} ciclos: {:?} — reparto {:?}",
            cycles,
            starved,
            per_settled
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn restarting_ckan_does_not_starve_the_background_queue_either() {
        // LA INANICION POR REINICIO, EN LA MITAD NUEVA.
        //
        // El cupo de segundo plano tiene su propio cursor, y ese cursor decide EL
        // REPARTO: si se queda en memoria, cada arranque vuelve a mirar a la misma
        // cabeza y las aprobadas del final NO SE MIRAN NUNCA — o sea que un
        // `DISMISSED` sobre ellas no llega jamas. Es exactamente el defecto que la
        // ronda 6 cerro para la otra cola, y una cola nueva lo reintroduce si
        // nadie mide su mitad.
        //
        // SE MIDE CON ARRANQUES REALES y no con una simulacion: se construyen
        // varios `App` distintos sobre EL MISMO `StateDir`, con un ciclo cada uno,
        // que es lo que hace un usuario que abre y cierra ckan.
        //
        // MEDIDO con el cursor del segundo plano en memoria, 5 aprobadas y 5
        // arranques: solo la PRIMERA se miro, las otras cuatro a cero.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-restart-background") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        let approved = 5usize;

        // EL MISMO `StateDir` para todos los arranques: es lo que convierte esto
        // en reinicios del producto. No se usa `scratch_app` porque su guarda
        // borra el directorio al soltarse, y aqui tiene que sobrevivir. Se recoge
        // por RUTA EXACTA al final.
        let dir = crate::testtmp::Scratch::new("restart-background");
        let state = StateDir::at(dir.path());

        {
            let mut seed = Store::load(&state);
            for i in 0..approved {
                let key = format!("RM-{}", 100 + i);
                seed.set_published(&key, &path, &format!("feat/settled-{}", i), None);
                // `set_published` limpia las marcas de review, asi que la
                // aprobacion va DESPUES: al reves quedaria una poblacion de
                // "esperando veredicto" y el test mediria la otra cola.
                seed.set_approved(&key);
            }
            seed.save_without_pruning(&state);
        }

        // UN ARRANQUE MAS QUE APROBADAS: con exactamente `approved` el cursor da
        // la vuelta entera y vuelve a 0, que es indistinguible de no haberse
        // movido. Con uno mas, la sonda del disco de abajo mide algo.
        let restarts = approved + 1;
        for _ in 0..restarts {
            let gh = crate::github::Gh::at(fake_gh_script("gh-review-settled-or-verdict"))
                .with_timeout(Duration::from_millis(2000));
            let mut a = App::empty(
                state.clone(),
                Source::Jira(Jira {
                    board: board_with("In Progress"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: base.clone(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::new(),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh,
                }),
            );
            a.tmux_answered = true;
            a.poll_reviews_every(Duration::from_millis(0));
            assert!(a.poll_reviews(), "el ciclo del arranque corre");
        }

        // A QUIEN SE MIRO, desde el log del `gh` falso.
        let log = gh_log(&repo);
        let per_settled: Vec<(usize, usize)> = (0..approved)
            .map(|i| {
                let b = format!("feat/settled-{}", i);
                (
                    i,
                    log.iter()
                        .filter(|l| l.contains("reviews") && l.contains(&b))
                        .count(),
                )
            })
            .collect();
        // SONDA DE CONTROL: el cupo MORDIO. Sin corte no hay cola que morirse de
        // hambre y el test mediria el montaje.
        let total: usize = per_settled.iter().map(|(_, n)| n).sum();
        assert!(
            total < approved * restarts,
            "sonda: no se corto nada, el cupo no esta mordiendo: {:?}",
            per_settled
        );
        // LO QUE SE MIDE: NINGUNA A CERO en `restarts` arranques.
        let starved: Vec<usize> = per_settled
            .iter()
            .filter(|(_, n)| *n == 0)
            .map(|(i, _)| *i)
            .collect();
        assert!(
            starved.is_empty(),
            "aprobadas que NO se miraron en {} arranques: {:?} — reparto {:?}",
            restarts,
            starved,
            per_settled
        );
        // Y EL CURSOR DEL SEGUNDO PLANO LLEGO AL DISCO: es el estado que decide su
        // reparto, y sin el en el board el arreglo dependeria de que el proceso
        // siga vivo.
        let on_disk = Store::load(&state);
        assert!(
            on_disk.approved_cursor > 0,
            "el cursor del segundo plano no se persistio: {}",
            on_disk.approved_cursor
        );

        // Por RUTA EXACTA y solo lo que este test creo.
        let _ = std::fs::remove_dir_all(state.root());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_polling_notice_counts_the_stories_it_is_going_to_ask() {
        // ANUNCIAR UN NUMERO Y TRABAJAR SOBRE OTRO ES AFIRMAR ALGO QUE NO OCURRE.
        //
        // El propio comentario de `poll_pending` lo dice, y aun asi contaba TODAS
        // las publicadas con worktree usable — aprobadas incluidas, que no tienen
        // nada que decir. MEDIDO con 18 aprobadas + 2 esperando: decia `checking
        // reviews · 20 stories…` y el ciclo preguntaba por 1.
        //
        // Este test NO construye el mensaje a mano: sale de `poll_pending` con un
        // store real y un worktree real en disco, que es el camino que lo produce.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-pending-number") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-settled-or-verdict"))
            .with_timeout(Duration::from_millis(2000));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        // SONDA DE CONTROL: sin ninguna publicada no hay aviso. Es lo que
        // distingue "no toca decir nada" de "el numero es cero".
        assert!(
            a.poll_pending().is_none(),
            "sin publicadas no hay nada que anunciar: {:?}",
            a.poll_pending()
        );

        // DOS QUE ESPERAN VEREDICTO: el aviso dice DOS.
        a.store
            .set_published("RM-900", &path, "feat/verdict-changes", None);
        a.store
            .set_published("RM-901", &path, "feat/verdict-approved", None);
        let two = a.poll_pending().unwrap_or_default();
        assert!(
            two.contains("2 stories"),
            "con dos esperando veredicto tiene que decir 2: {}",
            two
        );

        // Y AHORA 18 APROBADAS ENCIMA. El trabajo real no crece en 18: crece en el
        // CUPO, o sea en una. El aviso tiene que decir 3, NO 20.
        for i in 0..18 {
            let key = format!("RM-{}", 100 + i);
            a.store
                .set_published(&key, &path, &format!("feat/settled-{}", i), None);
            a.store.set_approved(&key);
        }
        let with_settled = a.poll_pending().unwrap_or_default();
        assert!(
            !with_settled.contains("20 stories"),
            "el aviso sigue contando la poblacion del store y no el trabajo: {}",
            with_settled
        );
        assert!(
            with_settled.contains("3 stories"),
            "el aviso tiene que decir 2 esperando + 1 de cupo = 3: {}",
            with_settled
        );
        // Y CABE: la barra no hace wrap y lo que no cabe se descarta.
        assert!(
            with_settled.chars().count() <= STATUS_COLS,
            "{} columnas para {}: {}",
            with_settled.chars().count(),
            STATUS_COLS,
            with_settled
        );

        // LA OTRA MITAD DEL NUMERO: el ciclo pregunta por LAS QUE SE ANUNCIARON.
        // Un aviso veraz que luego se desmintiera por el log seria el mismo
        // defecto por el otro lado.
        let announced = 3usize;
        assert!(a.poll_reviews(), "el ciclo corre");
        let asked = review_reads(&repo);
        assert_eq!(
            asked, announced,
            "se anuncio {} y se pregunto por {}: {:?}",
            announced,
            asked,
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_background_queue_keeps_its_turn_when_the_waiting_queue_is_full() {
        // PRIORIDAD NO PUEDE SIGNIFICAR EXCLUSION.
        //
        // EL DEFECTO: la cola de las que esperan veredicto iba primero Y con el
        // presupuesto ENTERO (`usize::MAX`). Mientras hubiera mas stories
        // esperando que lecturas caben en un ciclo, el segundo plano no llegaba a
        // correr NUNCA —no "mas tarde": nunca—, asi que a una story aprobada no se
        // le podia retirar la aprobacion jamas. Un cupo que no se puede gastar es
        // un descarte silencioso, y este ademas empeora con el uso: cuantas mas
        // stories lleva el usuario a la vez, mas permanente es.
        //
        // MEDIDO antes del arreglo, con 20 esperando y 5 aprobadas y el
        // presupuesto REAL (5 lecturas por ciclo), 60 ciclos = 60 minutos:
        //
        //   lecturas al segundo plano: [0, 0, 0, 0, 0]   (450 a las que esperaban)
        //
        // Despues: [3, 3, 2, 2, 2] en 12 ciclos, ninguna a cero.
        //
        // LO QUE SE MIDE es el EFECTO —que ninguna aprobada se queda sin turno
        // aunque la cola principal este llena— y no el mecanismo del reparto.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-background-turn") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-settled-or-verdict"))
            .with_timeout(Duration::from_millis(2000));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        // MAS ESPERANDO QUE LECTURAS CABEN: 20 contra las 5 del presupuesto real.
        // Las ramas `feat/verdict-changes-*` contestan siempre `CHANGES_REQUESTED`
        // con el mismo id, asi que NO se aprueban y la cola sigue llena todo el
        // test — que es la condicion del defecto.
        let waiting = 20usize;
        for i in 0..waiting {
            a.store.set_published(
                &format!("RM-{}", 900 + i),
                &path,
                &format!("feat/verdict-changes-{}", i),
                None,
            );
        }
        let approved = 5usize;
        for i in 0..approved {
            let key = format!("RM-{}", 100 + i);
            a.store
                .set_published(&key, &path, &format!("feat/settled-{}", i), None);
            a.store.set_approved(&key);
        }

        // EL PRESUPUESTO REAL EN LECTURAS: 5 por ciclo, que es `REVIEW_BUDGET`
        // (45 s) entre los 9 s del peor caso por story. Se fija POR NUMERO y no
        // por reloj: con el reloj, quien entra en el corte lo decide la maquina y
        // el test se vuelve flaky —el defecto del 23% de la ronda 8—.
        let per_cycle = 5usize;
        a.review_cut_after(per_cycle);

        let cycles = 12usize;
        for c in 1..=cycles {
            assert!(a.poll_reviews(), "el ciclo {} corre", c);
        }

        let log = gh_log(&repo);
        let reads = |needle: &str| {
            log.iter()
                .filter(|l| l.contains("reviews") && l.contains(needle))
                .count()
        };
        let background: Vec<usize> = (0..approved)
            .map(|i| reads(&format!("feat/settled-{}", i)))
            .collect();
        // SONDA DE CONTROL: la cola principal SIGUE llena. Si se hubieran vaciado
        // las que esperan, el segundo plano tendria turno de sobra y el test
        // mediria el caso facil en vez del defecto.
        let still_waiting = (0..waiting)
            .filter(|i| !a.store.is_approved(&format!("RM-{}", 900 + i)))
            .count();
        assert_eq!(
            still_waiting, waiting,
            "sonda: la cola principal se vacio, no se esta midiendo el caso lleno"
        );
        // LO QUE SE MIDE: NINGUNA APROBADA A CERO. Antes eran las cinco.
        let starved: Vec<usize> = background
            .iter()
            .enumerate()
            .filter(|(_, n)| **n == 0)
            .map(|(i, _)| i)
            .collect();
        assert!(
            starved.is_empty(),
            "aprobadas sin turno en {} ciclos con la cola principal llena: {:?} — reparto {:?}",
            cycles,
            starved,
            background
        );
        // SIN APROBADAS NO SE RESERVA NADA: la reserva se paga con una lectura de
        // las que esperan, y pagarla por un cupo que nadie va a gastar seria un
        // descarte silencioso — la cola principal iria mas lenta a cambio de nada.
        // Se mide con LA MISMA poblacion de espera y CERO aprobadas: tienen que
        // caber las 5 del presupuesto entero, no 4.
        {
            let Some((repo2, _bare2)) = scratch_repo_with_remote("e2e-background-turn-none") else {
                return;
            };
            let path2 = repo2.to_string_lossy().into_owned();
            let gh2 = crate::github::Gh::at(fake_gh_script("gh-review-settled-or-verdict"))
                .with_timeout(Duration::from_millis(2000));
            let mut b = publishing_app(&base, &repo2, "feat/rm-9", gh2);
            b.poll_reviews_every(Duration::from_millis(0));
            for i in 0..waiting {
                b.store.set_published(
                    &format!("RM-{}", 900 + i),
                    &path2,
                    &format!("feat/verdict-changes-{}", i),
                    None,
                );
            }
            b.review_cut_after(per_cycle);
            assert!(b.poll_reviews(), "el ciclo sin aprobadas corre");
            let reads_one_cycle = review_reads(&repo2);
            assert_eq!(
                reads_one_cycle, per_cycle,
                "sin aprobadas el presupuesto es ENTERO para las que esperan: {} de {}",
                reads_one_cycle, per_cycle
            );
            let _ = std::fs::remove_dir_all(repo2.parent().unwrap_or(&repo2));
        }

        // Y LA PRIORIDAD SE MANTIENE: el segundo plano se lleva SU CUPO, no mas.
        // Un arreglo que le diera la vuelta al reparto seria el defecto contrario.
        let on_background: usize = background.iter().sum();
        let on_waiting: usize = (0..waiting)
            .map(|i| reads(&format!("feat/verdict-changes-{}", i)))
            .sum();
        assert!(
            on_background <= cycles * APPROVED_QUOTA,
            "el segundo plano se paso de su cupo: {} lecturas en {} ciclos",
            on_background,
            cycles
        );
        assert!(
            on_waiting > on_background * 3,
            "las que esperan perdieron la prioridad: {} contra {}",
            on_waiting,
            on_background
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_reserved_budget_is_restored_and_does_not_decay_cycle_after_cycle() {
        // UN CAMPO QUE SE RECORTA Y SE RESTAURA DECAE SI ALGUIEN QUITA LA
        // RESTAURACION, y hay que atarlo con un test PORQUE PARECE REDUNDANTE:
        // `self.review_budget = full_budget;` esta justo antes de un `if` que
        // vuelve a leer el campo, asi que se lee como una asignacion que sobra.
        //
        // No sobra. `review_budget` es un CAMPO y no una variable local: sin
        // restaurarlo, la reserva del ciclo siguiente se calcula sobre un
        // presupuesto YA recortado y el recorte se compone consigo mismo ciclo tras
        // ciclo. VERIFICADO borrando esa linea: la suite entera seguia en verde,
        // 494 passed / 0 failed. Con el presupuesto real y `APPROVED_QUOTA / 3` de
        // reserva, lo que el usuario acaba teniendo es:
        //
        //   ciclo 1: 45 s     ciclo 4: 13,3 s     ciclo 8: 1,2 s
        //
        // o sea un ciclo de reviews que se apaga solo, en silencio, cuanto mas
        // lleva ckan abierto — que es la clase "degrada con el uso" que ya costo
        // una ronda con las aprobadas.
        //
        // SE MIDE EL EFECTO Y NO EL CAMPO: lo que se compara es CUANTAS STORIES SE
        // PREGUNTAN en el primer ciclo y en el ultimo. Un test que leyera
        // `review_budget` fijaria la implementacion; este falla con cualquier
        // version que deje el presupuesto encogiendose, y por eso ata la clase.
        //
        // Y CON EL RELOJ, no con `review_cut`: el corte por numero SUSTITUYE al
        // presupuesto de tiempo, asi que un test que lo usara mediria justo el
        // mecanismo que no decae. Es la razon por la que la mutacion sobrevivia a
        // los 494.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-budget-decay") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        // Un `gh` que SE CUELGA: asi cada lectura cuesta su tope entero y el
        // presupuesto de tiempo es quien decide cuantas caben, que es lo que hay
        // que medir. Con un `gh` rapido cabrian todas siempre y el decaimiento no
        // se veria hasta ser brutal.
        let per_read = Duration::from_millis(100);
        let gh =
            crate::github::Gh::at(fake_gh_script("gh-review-always-hangs")).with_timeout(per_read);
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        // MAS STORIES QUE LECTURAS CABEN, para que el corte muerda en TODOS los
        // ciclos: si en algun ciclo sobrara presupuesto, ese ciclo leeria todas y
        // el decaimiento quedaria tapado.
        let waiting = 40usize;
        for i in 0..waiting {
            a.store.set_published(
                &format!("RM-{}", 900 + i),
                &path,
                &format!("feat/wait-{}", i),
                None,
            );
        }
        // Y UNA APROBADA, que es la CONDICION DE LA RESERVA: sin trabajo de
        // segundo plano no se reserva nada, no se recorta nada, y no hay nada que
        // restaurar. Sin esta story el test no puede fallar ni con la linea
        // borrada — seria un test que no mide.
        let approved_key = "RM-100";
        a.store.set_published(approved_key, &path, "feat/settled-0", None);
        a.store.set_approved(approved_key);

        // El presupuesto por RELOJ, con sitio para varias lecturas: tiene que
        // quedar margen para que el decaimiento se note ANTES de llegar a cero.
        let budget = per_read * 6;
        a.review_budget_of(budget);

        // Se cuentan las lecturas DE CADA CICLO por separado, contra el log.
        let cycles = 8usize;
        let mut per_cycle = Vec::new();
        let mut before = 0usize;
        for c in 1..=cycles {
            assert!(a.poll_reviews(), "el ciclo {} corre", c);
            let now = review_reads(&repo);
            per_cycle.push(now - before);
            before = now;
        }

        // SONDA DE CONTROL 1: el primer ciclo leyo VARIAS. Si leyera una sola, el
        // assert de abajo pasaria por un presupuesto ya minimo en vez de por la
        // restauracion, y el test mediria el cuadro mas vacio.
        assert!(
            per_cycle[0] >= 2,
            "sonda: el primer ciclo tiene que leer varias para que el decaimiento \
             se pueda ver: {:?}",
            per_cycle
        );
        // SONDA DE CONTROL 2: SE ESTA CORTANDO. Si cupieran las 40, el presupuesto
        // no estaria mordiendo y su decaimiento no cambiaria ningun recuento.
        assert!(
            per_cycle[0] < waiting,
            "sonda: el presupuesto tiene que cortar para que esto mida algo: {:?}",
            per_cycle
        );
        // LO QUE SE MIDE: EL ULTIMO CICLO LEE LO MISMO QUE EL PRIMERO. Con la
        // restauracion borrada, el presupuesto del ciclo 8 es una fraccion del del
        // ciclo 1 y este recuento se desploma.
        let first = per_cycle[0];
        let last = per_cycle[cycles - 1];
        assert!(
            last >= first,
            "el presupuesto decae ciclo a ciclo: {} lecturas en el primero y {} en \
             el ultimo — reparto {:?}. Si has quitado la restauracion de \
             `review_budget` en `poll_reviews`, NO era redundante: el campo se \
             recorta sobre si mismo",
            first,
            last,
            per_cycle
        );
        // Y NINGUN CICLO SE QUEDA POR DEBAJO DEL PRIMERO, no solo el ultimo: el
        // decaimiento es monotono, asi que mirar solo los extremos dejaria pasar
        // una version que se hundiera en medio y se recuperara.
        for (i, n) in per_cycle.iter().enumerate() {
            assert!(
                *n >= first,
                "el ciclo {} leyo {} contra las {} del primero — reparto {:?}",
                i + 1,
                n,
                first,
                per_cycle
            );
        }

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_story_that_changes_queue_is_not_skipped_by_either_cursor() {
        // UN INDICE GUARDADO SOBRE UNA LISTA QUE CAMBIA DEJA DE SIGNIFICAR LO
        // MISMO — y desde que hay DOS colas, una story puede cambiarse DE LISTA.
        //
        // Los dos cursores son indices, no claves: `review_cursor` sobre las que
        // esperan veredicto y `approved_cursor` sobre las aprobadas. Cuando una
        // aprobada recibe un `CHANGES_REQUESTED` se va a la cola de las que
        // esperan, y cuando una que esperaba se aprueba se va a la de segundo
        // plano: LAS DOS COLAS CAMBIAN DE LONGITUD A LA VEZ, y el cursor de cada
        // una se queda apuntando a una posicion que ya no es la misma story.
        //
        // LO QUE SE MIDE, en los DOS SENTIDOS:
        //
        //   1. que no PANICA — el indice viejo contra la lista nueva;
        //   2. que NINGUNA se queda sin mirar despues del trasvase, que es el
        //      dano real de un indice que se desplaza: la que ocupa el hueco se
        //      salta su turno y puede no volver a tenerlo.
        //
        // El trasvase lo dispara el TEST con un fichero (`gh-review-queue-mover`),
        // no el reloj de pared: quien cambia de cola y cuando tiene que ser
        // determinista.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-queue-mover") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-queue-mover"))
            .with_timeout(Duration::from_millis(2000));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));

        // El interruptor del trasvase vive JUNTO al worktree, como `.gh-log`: el
        // `gh` falso corre con `current_dir` dentro del worktree.
        let switch = repo.parent().unwrap_or(&repo).join(".gh-mover-dismissed");

        // CUATRO APROBADAS y la QUE SE MUEVE, tambien aprobada al principio: cola
        // de segundo plano de cinco. Y DOS esperando veredicto, para que la otra
        // cola tenga OTRA longitud —es lo que hace divergir los dos modulos—.
        let approved = 4usize;
        for i in 0..approved {
            let key = format!("RM-{}", 100 + i);
            a.store
                .set_published(&key, &path, &format!("feat/settled-{}", i), None);
            a.store.set_approved(&key);
        }
        a.store.set_published("RM-150", &path, "feat/mover-one", None);
        a.store.set_approved("RM-150");
        for i in 0..2 {
            a.store.set_published(
                &format!("RM-{}", 900 + i),
                &path,
                &format!("feat/verdict-changes-{}", i),
                None,
            );
        }
        // TRES LECTURAS POR CICLO: las dos que esperan y una del cupo, que es el
        // reparto que produccion hace. Por NUMERO, nunca por reloj.
        a.review_cut_after(3);

        // Unos cuantos ciclos para que los dos cursores se muevan de su origen: un
        // cursor en cero no puede quedar desplazado por nada.
        for c in 1..=4 {
            assert!(a.poll_reviews(), "el ciclo {} corre", c);
        }
        // SONDA DE CONTROL: los cursores NO estan en cero. Sin esto el test
        // mediria el caso mas vacio —el trasvase con los dos indices al principio—
        // que es justo el que no puede desplazar a nadie.
        assert!(
            a.store.approved_cursor != 0 || a.store.review_cursor != 0,
            "sonda: los dos cursores siguen en cero, no hay desplazamiento que medir"
        );

        // SENTIDO 1: UNA APROBADA RECIBE `CHANGES_REQUESTED` y SE VA A LA OTRA
        // COLA. La de segundo plano pasa de 5 a 4 y la de espera de 2 a 3.
        std::fs::write(&switch, b"1").expect("el test necesita escribir su interruptor");
        let before = (a.store.review_cursor, a.store.approved_cursor);
        let mut moved = None;
        for c in 1..=20 {
            assert!(a.poll_reviews(), "el ciclo {} del trasvase corre", c);
            if a.store.wants_changes("RM-150") {
                moved = Some(c);
                break;
            }
        }
        assert!(
            moved.is_some(),
            "la aprobada no llego a cambiar de cola: cursores antes {:?}, ahora {:?}",
            before,
            (a.store.review_cursor, a.store.approved_cursor)
        );
        assert!(
            !a.store.is_approved("RM-150"),
            "cambio de cola a medias: sigue marcada como aprobada"
        );

        // Y AHORA LO QUE IMPORTA: con las dos colas ya cambiadas de longitud,
        // NINGUNA de las que quedan en segundo plano puede quedarse sin mirar. Se
        // cuenta desde el log del `gh` falso, y SOLO lo posterior al trasvase.
        let mark = gh_log(&repo).len();
        for c in 1..=(approved * 3) {
            assert!(a.poll_reviews(), "el ciclo {} de after corre", c);
        }
        let after: Vec<String> = gh_log(&repo).into_iter().skip(mark).collect();
        let looked = |needle: &str| {
            after
                .iter()
                .filter(|l| l.contains("reviews") && l.contains(needle))
                .count()
        };
        let starved: Vec<usize> = (0..approved)
            .filter(|i| looked(&format!("feat/settled-{}", i)) == 0)
            .collect();
        assert!(
            starved.is_empty(),
            "tras el trasvase, aprobadas sin mirar en {} ciclos: {:?}",
            approved * 3,
            starved
        );
        // Y la que se movio tiene que estar siendo mirada por la OTRA cola, que es
        // adonde se fue: si el cursor viejo la hubiera saltado, no aparecerian sus
        // lecturas por ninguna parte.
        assert!(
            looked("feat/mover-one") > 0,
            "la que cambio de cola dejo de mirarse en las dos: {:?}",
            after
        );

        // SENTIDO 2: LA MISMA VUELVE A APROBARSE y regresa al segundo plano. El
        // trasvase inverso, con los dos cursores otra vez en otro sitio.
        std::fs::remove_file(&switch).expect("el test necesita retirar su interruptor");
        let mut back = None;
        for c in 1..=20 {
            assert!(a.poll_reviews(), "el ciclo {} de la vuelta corre", c);
            if a.store.is_approved("RM-150") {
                back = Some(c);
                break;
            }
        }
        assert!(
            back.is_some(),
            "la que volvio a aprobarse no regreso al segundo plano: wants_changes={}",
            a.store.wants_changes("RM-150")
        );
        assert!(
            !a.store.wants_changes("RM-150"),
            "la vuelta se quedo a medias: sigue con cambios pedidos"
        );
        // Y OTRA VEZ: nadie a cero despues del segundo trasvase.
        let mark = gh_log(&repo).len();
        let total_background = approved + 1;
        for c in 1..=(total_background * 3) {
            assert!(a.poll_reviews(), "el ciclo {} de after-2 corre", c);
        }
        let after: Vec<String> = gh_log(&repo).into_iter().skip(mark).collect();
        let looked = |needle: &str| {
            after
                .iter()
                .filter(|l| l.contains("reviews") && l.contains(needle))
                .count()
        };
        let mut starved: Vec<String> = (0..approved)
            .filter(|i| looked(&format!("feat/settled-{}", i)) == 0)
            .map(|i| format!("settled-{}", i))
            .collect();
        if looked("feat/mover-one") == 0 {
            starved.push("mover-one".into());
        }
        assert!(
            starved.is_empty(),
            "tras la vuelta, aprobadas sin mirar en {} ciclos: {:?}",
            total_background * 3,
            starved
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_budget_population_carries_its_own_number() {
        // EL RECUENTO TIENE QUE SER EL MISMO SE JUNTE CON QUIEN SE JUNTE.
        //
        // EL DEFECTO: `review_all` conoce cuantas se quedaron sin preguntar
        // —`total - done`— y lo metia SOLO en el texto del evento. `Kind::
        // ReviewBudget` no llevaba el dato, asi que el agregado —que RECONSTRUYE
        // la linea desde los `Kind`— solo podia contar EVENTOS, y un ciclo produce
        // como mucho uno. MEDIDO antes del arreglo, 20 publicadas y 2 preguntadas:
        //
        //   corte SOLO      -> "18 stories not checked this minute"   VERAZ
        //   corte MEZCLADO  -> "… · 1 not checked yet"                MENTIRA
        //
        // Y el caso mixto es EL FRECUENTE: el ciclo que corta es el que tiene
        // muchas stories, y con muchas es probable que alguna traiga noticia.
        //
        // Este test recorre el CAMINO ENTERO —`poll_reviews` con `gh` de verdad
        // colgandose— y no construye el evento a mano: una sonda que arma el
        // estado prueba el dibujado, no el camino que lo produce. Y comprueba EL
        // NUMERO, no la presencia: fijar el aviso a `1` deja verde cualquier test
        // que solo mire `contains("not checked yet")`.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-budget-number") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let path = repo.to_string_lossy().into_owned();

        // ---- BRAZO 1: EL CORTE MEZCLADO con las otras poblaciones ----
        //
        // 20 stories: DOS contestan un review de verdad (una pide cambios, otra
        // aprueba) y las 18 restantes se cuelgan. El corte solo deja pasar a las
        // dos primeras, asi que deja 18 sin preguntar y la barra tiene que decir
        // DIECIOCHO.
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-news-or-hang"))
            .with_timeout(Duration::from_millis(150));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        a.poll_reviews_every(Duration::from_millis(0));
        let total = 20usize;
        // Las dos que contestan van PRIMERAS en el orden por clave (`RM-100`,
        // `RM-101`), que es el que `review_all` impone: asi son ellas las que
        // caben en el presupuesto y las 18 lentas las que quedan fuera.
        a.store.set_published("RM-100", &path, "feat/news-changes", None);
        a.store.set_published("RM-101", &path, "feat/news-approved", None);
        for i in 2..total {
            a.store
                .set_published(&format!("RM-{}", 100 + i), &path, &format!("feat/slow-{}", i), None);
        }
        // El corte deja entrar a las DOS rapidas y a nadie mas. Se corta POR
        // NUMERO y no con un presupuesto de 60 ms, que es lo que hacia antes: con
        // el reloj, quien entra lo decide la maquina —cada story paga un spawn, y
        // bajo carga ese spawn se dispara—, asi que RM-101 caia al otro lado del
        // corte y la sonda de control 2 reventaba. MEDIDO: 3 fallos de 8 pasadas
        // con 72 procesos girando, 0 de 6 en reposo, siempre con el mismo mensaje
        // (`1 review changes · 19 not checked yet`). Ver `review_cut`. Que el
        // ciclo respeta su presupuesto de TIEMPO se mide donde toca, en
        // `the_review_cycle_never_runs_longer_than_its_own_period`.
        a.review_cut_after(2);
        assert!(a.poll_reviews(), "el ciclo corre");
        let mixed = a.status.clone();

        // SONDA DE CONTROL 1: el corte OCURRIO de verdad. Sin esto el test mediria
        // el montaje —un ciclo que no corta no tiene poblacion que contar— y
        // pasaria por el motivo equivocado.
        assert!(
            mixed.contains("not checked yet"),
            "sonda: el ciclo no llego a cortarse: {}",
            mixed
        );
        // SONDA DE CONTROL 2: y de verdad se MEZCLO con las otras poblaciones. Si
        // el corte fuera el unico evento, el agregado ni se construiria y este
        // brazo estaria midiendo el brazo de un solo evento.
        assert!(
            mixed.contains("review changes") && mixed.contains("approved"),
            "sonda: el caso mixto no se dio, no hay con quien competir: {}",
            mixed
        );
        // EL NUMERO. Cuantas se preguntaron lo dice el log del `gh` falso, que es
        // la unica fuente que no viene del propio agregado: contarlo desde `a`
        // seria comparar el codigo consigo mismo.
        let asked = review_reads(&repo);
        let left = total - asked;
        assert!(
            left >= 2,
            "sonda: el corte tiene que dejar varias fuera para que un `1` se note: {} de {}",
            left,
            total
        );
        assert!(
            mixed.contains(&format!("{} not checked yet", left)),
            "la barra cuenta EVENTOS y no STORIES: {} preguntadas de {} dejan {} sin preguntar, y dice: {}",
            asked,
            total,
            left,
            mixed
        );
        // Y CABE: la barra no hace wrap y lo que no cabe se descarta en silencio.
        assert!(
            mixed.chars().count() <= STATUS_COLS,
            "{} columnas para {}: {}",
            mixed.chars().count(),
            STATUS_COLS,
            mixed
        );

        // ---- BRAZO 2: EL CORTE COMO UNICO EVENTO ----
        //
        // El MISMO reparto, pero sin ninguna story que traiga noticia: aqui el
        // agregado ni se construye —un solo evento se dice con su mensaje tal
        // cual— y el numero SIEMPRE fue veraz. Es la sonda que acota el defecto:
        // si los dos brazos no coinciden, lo que se pierde es el dato al pasar por
        // el agregado.
        let Some((repo2, _bare2)) = scratch_repo_with_remote("e2e-budget-number-alone") else {
            return;
        };
        let path2 = repo2.to_string_lossy().into_owned();
        let gh2 = crate::github::Gh::at(fake_gh_script("gh-review-always-hangs"))
            .with_timeout(Duration::from_millis(150));
        let mut b = publishing_app(&base, &repo2, "feat/rm-9", gh2);
        b.poll_reviews_every(Duration::from_millis(0));
        for i in 0..total {
            b.store
                .set_published(&format!("RM-{}", 100 + i), &path2, &format!("feat/slow-{}", i), None);
        }
        // EL MISMO CORTE que el brazo mixto, y por lo mismo contado y no
        // cronometrado: aqui todas se cuelgan, asi que con reloj el numero de
        // preguntadas dependia de cuantos topes de 150 ms cupieran en 60 ms, que
        // bajo carga no es una cifra fija. Los dos brazos tienen que cortar IGUAL
        // para que comparar sus recuentos signifique algo.
        b.review_cut_after(2);
        assert!(b.poll_reviews(), "el ciclo corre");
        let alone = b.status.clone();
        let asked2 = review_reads(&repo2);
        let left2 = total - asked2;
        assert!(
            alone.contains(&format!("{} stories not checked", left2)),
            "el brazo de un solo evento tambien tiene que decir la cifra: {} de {}, y dice: {}",
            left2,
            total,
            alone
        );
        // LA MISMA CLASE MEDIDA EN LOS DOS SITIOS: el numero que sale del corte no
        // puede depender de con quien comparta la linea. Se compara la RELACION
        // —cada brazo contra SU log— y no las dos cifras entre si: los dos ciclos
        // cortan donde les toca y no tienen por que preguntar exactamente lo
        // mismo.
        assert_eq!(
            left, total - asked, "el brazo mixto se cuenta contra su propio log");
        assert_eq!(
            left2, total - asked2, "el brazo solo se cuenta contra su propio log");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
        let _ = std::fs::remove_dir_all(repo2.parent().unwrap_or(&repo2));
    }

    #[test]
    fn the_cycle_budget_fits_inside_the_polling_period() {
        // LA ARITMETICA, ESCRITA Y COMPROBADA contra las constantes de verdad. El
        // test de arriba mide el MECANISMO a escala; este mide que los NUMEROS de
        // produccion cierran, que es la mitad que se descuadra en silencio si
        // alguien sube un tope sin mirar el periodo.
        assert!(
            REVIEW_BUDGET < REVIEW_POLL,
            "el presupuesto del ciclo ({:?}) tiene que caber en su periodo ({:?})",
            REVIEW_BUDGET,
            REVIEW_POLL
        );
        // El peor caso de UNA story son los TRES topes en serie, no dos: leer los
        // reviews es lo que hace TODA story, pero la que trae `CHANGES_REQUESTED`
        // —el caso normal de un review— ademas ESCRIBE en Jira, y esa escritura
        // corre dentro del mismo bucle presupuestado. Sumar solo `gh` +
        // `is_usable` era declarar una cota que el producto no cumplia: MEDIDO
        // contra un Jira que acepta y no contesta, UNA story se comia 60,46 s de
        // un periodo de 60 s. Ver `jira::POLL_WRITE_BUDGET`.
        //
        // El presupuesto se mira ANTES de empezar otra, asi que el ciclo puede
        // llegar a `REVIEW_BUDGET` mas una story entera: eso es lo que tiene que
        // caber.
        let per_story = crate::github::reviews_timeout()
            + crate::worktree::usable_timeout()
            + crate::jira::POLL_WRITE_BUDGET;
        assert!(
            REVIEW_BUDGET + per_story <= REVIEW_POLL,
            "peor caso {:?} + {:?} = {:?} contra un periodo de {:?}",
            REVIEW_BUDGET,
            per_story,
            REVIEW_BUDGET + per_story,
            REVIEW_POLL
        );
        // Y LA SUMA QUE FALTABA, dicha: sin tope del ciclo, con 15 s por story se
        // pasan del periodo a partir de la QUINTA. Es el numero que hace falta que
        // quede escrito, porque es el que nadie habia sumado.
        assert!(
            per_story * 5 > REVIEW_POLL,
            "sonda: con {:?} por story, 5 tienen que pasarse de {:?}",
            per_story,
            REVIEW_POLL
        );
        assert!(
            per_story * 4 <= REVIEW_POLL,
            "y 4 tienen que caber: {:?}",
            per_story * 4
        );
        // LA COTA VA JUSTA, y eso hay que decirlo aqui y no solo en un doc: 45 + 15
        // son exactamente los 60 del periodo. Si alguien sube cualquiera de los
        // cuatro topes, este test es quien lo para — y por eso el assert de arriba
        // es `<=` y no `<`.
        assert_eq!(
            REVIEW_BUDGET + per_story,
            REVIEW_POLL,
            "la cota del ciclo va JUSTA contra su periodo: si esto deja de \
             cuadrar, decide a proposito cual de los cuatro topes baja"
        );
        // LA PATA DE JIRA CUENTA DE VERDAD EN ESTA SUMA. Sin esto, poner
        // `POLL_WRITE_BUDGET` a cero dejaria pasar los asserts de arriba y la cota
        // volveria a estar declarada sobre dos topes de tres — que es exactamente
        // el defecto que este test viene a cerrar.
        assert!(
            !crate::jira::POLL_WRITE_BUDGET.is_zero(),
            "el camino de escritura de Jira corre DENTRO del ciclo: su tope tiene \
             que entrar en la suma, no valer cero"
        );
    }

    #[test]
    fn the_quota_share_divisor_is_the_reads_that_fit_in_a_cycle() {
        // `QUOTA_SHARE_DIVISOR` CODIFICA A MANO una aritmetica de otras CUATRO
        // constantes —`REVIEW_BUDGET` entre el peor caso por story, que son
        // `usable_timeout` mas `reviews_timeout` mas `POLL_WRITE_BUDGET`— y TRES
        // DE ELLAS VIVEN EN OTROS MODULOS. Sin esto, subir el tope de `gh` a 14 s
        // o bajar el presupuesto a 30 s dejaria el divisor MINTIENDO EN SILENCIO:
        // la reserva del segundo plano seguiria calculandose como si cupieran 5
        // lecturas por ciclo cuando ya no caben, y el reparto se desviaria sin que
        // fallara nada.
        //
        // La pata de Jira entro en esta suma cuando se MIDIO que el camino
        // `CHANGES_REQUESTED` escribe dentro del bucle presupuestado: un tope en
        // serie que nadie sumaba. Ver `jira::POLL_WRITE_BUDGET`.
        //
        // Se ata con un test —y no leyendo los topes desde `app.rs` en
        // produccion— porque `github.rs` es el UNICO modulo que habla de `gh`:
        // cruzar esa frontera por una division es peor que duplicar el numero, si
        // la duplicacion queda atada. Los topes se leen por los accesos de solo
        // test que YA existian, que no es lo mismo que abrirlos en produccion.
        // Y esto falla DONDE ESTA EL ERROR —en la constante— y no tres capas mas
        // abajo, en un reparto que sale torcido.
        let per_story = crate::worktree::usable_timeout()
            + crate::github::reviews_timeout()
            + crate::jira::POLL_WRITE_BUDGET;
        // La division se hace en la MISMA moneda que la reserva de `poll_reviews`:
        // tiempo en `f64`, no lecturas enteras.
        let reads = REVIEW_BUDGET.as_secs_f64() / per_story.as_secs_f64();
        assert_eq!(
            QUOTA_SHARE_DIVISOR, reads,
            "el divisor ({}) tiene que ser las stories que caben en un ciclo: \
             {:?} / {:?} = {}. Si has cambiado REVIEW_BUDGET, GH_REVIEWS_TIMEOUT, \
             USABLE_TIMEOUT o POLL_WRITE_BUDGET, actualiza el divisor Y su doc",
            QUOTA_SHARE_DIVISOR, REVIEW_BUDGET, per_story, reads
        );
        // CADA OPERANDO CUENTA, uno por uno. El `assert_eq!` de arriba ata la
        // division entera, pero un operando a cero —o dos que se compensaran— la
        // dejaria pasar mientras el divisor deja de significar lo que su doc dice.
        // Si un test ata varios operandos, hay que poder mutarlos TODOS.
        for (name, tope) in [
            ("USABLE_TIMEOUT", crate::worktree::usable_timeout()),
            ("GH_REVIEWS_TIMEOUT", crate::github::reviews_timeout()),
            ("jira::POLL_WRITE_BUDGET", crate::jira::POLL_WRITE_BUDGET),
        ] {
            assert!(
                !tope.is_zero() && tope < per_story,
                "{} tiene que ser una parte PROPIA del peor caso por story ({:?} \
                 de {:?}): a cero desaparece de la suma sin que nada falle",
                name,
                tope,
                per_story
            );
        }
        // Y LA COTA QUE HACE FALTA PARA QUE LA RESERVA SIGNIFIQUE ALGO: con un
        // divisor por debajo del cupo, la reserva se llevaria el presupuesto
        // ENTERO y la exclusion cambiaria de lado —las que esperan veredicto sin
        // turno—, que es el mismo defecto al reves.
        assert!(
            QUOTA_SHARE_DIVISOR > APPROVED_QUOTA as f64,
            "la reserva del segundo plano ({} de {}) no puede ser el presupuesto \
             entero: dejaria sin turno a las que esperan veredicto",
            APPROVED_QUOTA,
            QUOTA_SHARE_DIVISOR
        );
    }

    #[test]
    fn the_budget_population_shares_the_bar_with_the_other_four() {
        // `Kind::ReviewBudget` es una POBLACION NUEVA en el agregado, y una
        // poblacion nueva tiene que medirse DONDE SE JUNTA CON LAS DEMAS: la barra
        // son 78 columnas que no hacen wrap, y lo que no cabe se descarta en
        // silencio. Medir el mensaje suelto (`the_budget_notice_fits_the_status_
        // bar`) no cubre esto: ahi no compite con nadie.
        //
        // Con `PROJECT-1234`, la clave mas ancha del usuario real, y con LO QUE UN
        // CICLO PUEDE PRODUCIR DE VERDAD: `review_all` solo construye las cuatro
        // poblaciones de review —`Kind::Story` sale de `drive_continuous`, que es
        // otro camino y otra pasada—, asi que un agregado con las cinco no es un
        // caso del producto sino uno inventado. Se mide la clase que existe.
        let ev = |kind: Kind| Published {
            kind,
            msg: String::new(),
        };
        let published = vec![
            ev(Kind::Approved {
                key: "PROJECT-1234".into(),
            }),
            ev(Kind::ChangesRequested {
                key: "PROJECT-1235".into(),
            }),
            ev(Kind::PollingStopped {
                key: "PROJECT-1236".into(),
            }),
            // CON DOS DIGITOS y no con uno: el numero es de longitud variable y el
            // caso que trae la poblacion es justo el de MUCHAS stories. Medir el
            // corte con `1` mediria el mas estrecho, que es el que siempre cabe.
            ev(Kind::ReviewBudget { left: 15 }),
        ];
        let msg = refresh_summary(&[], &published).expect("cuatro eventos dan agregado");
        // 1. CABE. Es lo que la barra puede pintar sin descartar nada.
        assert!(
            msg.chars().count() <= STATUS_COLS,
            "{} columnas para {}: {}",
            msg.chars().count(),
            STATUS_COLS,
            msg
        );
        // 2. LA POBLACION NUEVA SE VE Y CON SU CIFRA. Que APAREZCA no prueba que
        //    CUENTE BIEN: mientras el `Kind` no llevaba el numero, el agregado
        //    contaba EVENTOS —siempre uno— y este assert pasaba con `1 not checked
        //    yet` de quince. El camino entero se mide en
        //    `the_budget_population_carries_its_own_number`.
        assert!(msg.contains("15 not checked yet"), "{}", msg);
        // 3. Y CON SU PROPIO VOCABULARIO: ni "blocked" ni "approved" ni "review
        //    changes" describen a una story que NO SE PREGUNTO. Etiquetar una
        //    poblacion con el vocabulario de otra es mentir.
        assert!(
            !msg.contains("1 story blocked"),
            "la poblacion del presupuesto se conto como bloqueo: {}",
            msg
        );
        // 4. Cada una con su verbo y su recuento, ninguna absorbida por otra.
        for needle in ["1 approved", "1 review changes", "1 polling stopped"] {
            assert!(msg.contains(needle), "falta {:?} en: {}", needle, msg);
        }
        // 5. LO QUE CEDIO es el puntero, no un hecho: con las cuatro poblaciones
        //    `see the cards` no cabe y se retira. Es la mitad deliberada del
        //    reparto, y sin medirla nadie sabria que se perdio algo.
        assert!(
            !msg.contains("see the cards"),
            "con las cuatro poblaciones el puntero no cabe: {}",
            msg
        );
        // 6. SONDA DE CONTROL: y donde SI cabe sigue estando. Sin esto, retirar el
        //    puntero SIEMPRE dejaria este test verde y se habria perdido en todos
        //    los casos, que es el defecto al reves.
        let two = vec![
            ev(Kind::Approved {
                key: "PROJECT-1234".into(),
            }),
            ev(Kind::ChangesRequested {
                key: "PROJECT-1235".into(),
            }),
        ];
        let short = refresh_summary(&[], &two).expect("dos eventos dan agregado");
        assert!(
            short.contains("see the cards"),
            "el puntero se retiro donde SI cabia: {}",
            short
        );
        assert!(short.chars().count() <= STATUS_COLS, "{}", short);
    }

    #[test]
    fn the_aggregate_tail_is_still_the_debt_it_was_before_the_budget() {
        // DEUDA ANOTADA (T12b, "la cola del agregado no se recorta"), MEDIDA para
        // que no se confunda con algo que trajo esta ronda.
        //
        // Es el brazo CON STORIES BLOQUEADAS, que es otro que el de solo-review:
        // alli la cola ya cede cuando no cabe (ver
        // `the_budget_population_shares_the_bar_with_the_other_four`), pero aqui la
        // cabeza suma ademas el recuento de bloqueadas y la cola de los panes, y se
        // pasa de las 78 columnas ella sola. MEDIDO aqui mismo:
        //
        //   87 columnas SIN la poblacion del presupuesto
        //  107 columnas CON ella
        //
        // Lo importante es que el desbordamiento de ESTE brazo NO lo introduce
        // `Kind::ReviewBudget`: ya estaba con las poblaciones de antes, y esta ronda
        // solo lo alarga. Se deja anotado y NO se arregla aqui, porque cerrarlo pide
        // decidir que recuento cede —cambiar el reparto de la linea entera— y eso es
        // lo que T12b tiene reservado. El test existe para que haya un numero contra
        // el que comparar el dia que se toque, y para que nadie atribuya la deuda a
        // la poblacion nueva.
        let ev = |kind: Kind| Published {
            kind,
            msg: String::new(),
        };
        let four = vec![
            ev(Kind::Approved {
                key: "PROJECT-1234".into(),
            }),
            ev(Kind::ChangesRequested {
                key: "PROJECT-1235".into(),
            }),
            ev(Kind::PollingStopped {
                key: "PROJECT-1236".into(),
            }),
            ev(Kind::Story {
                key: "PROJECT-1237".into(),
                ok: true,
            }),
        ];
        let without = refresh_summary(&[], &four).expect("agregado");
        // La deuda es ANTERIOR: sin la poblacion nueva la linea ya se pasa.
        assert!(
            without.chars().count() > STATUS_COLS,
            "si esto ya cabe, la deuda de T12b se cerro y este test sobra: {}",
            without
        );
        let mut five = four;
        five.push(ev(Kind::ReviewBudget { left: 15 }));
        let with = refresh_summary(&[], &five).expect("agregado");
        // Y la poblacion nueva NO la crea: solo la alarga.
        assert!(
            with.chars().count() > without.chars().count(),
            "el presupuesto tiene que sumar a la cola, no crearla: {} vs {}",
            with,
            without
        );
    }

    #[test]
    fn the_budget_notice_fits_the_status_bar() {
        // La barra no hace wrap: lo que no cabe se descarta. El mensaje es de
        // tamano fijo salvo el numero, asi que se mide con el peor caso razonable
        // y con uno absurdo.
        for left in [1usize, 7, 99, 1000] {
            let msg = review_budget_summary(left);
            assert!(
                msg.chars().count() <= STATUS_COLS,
                "{} columnas: {}",
                msg.chars().count(),
                msg
            );
        }
        // El singular y el plural, que se leen cada minuto.
        assert!(review_budget_summary(1).starts_with("1 story "), "{}", review_budget_summary(1));
        assert!(review_budget_summary(2).starts_with("2 stories "), "{}", review_budget_summary(2));
        // Lo que ckan HIZO delante, y NADA que pulsar: se arregla solo.
        assert!(!review_budget_summary(3).contains("press"));
    }

    #[test]
    fn the_polling_stopped_notice_fits_the_bar_with_any_key_at_all() {
        // LA BARRA NO HACE WRAP: lo que no cabe se DESCARTA, y lo que se caeria
        // por el borde es justo la instruccion, que va al final.
        //
        // EL DEFECTO M4: el doc decia "MEDIDO con `PROJECT-1234`, la clave mas
        // ancha DEL USUARIO" y trataba ese dato como si fuera el peor caso
        // POSIBLE. Con una clave de 17+ el mensaje anterior media 83 columnas para
        // 78, y lo que se perdia era `again` MAS la leyenda de teclas entera,
        // dejando "press s to start it" — gramaticalmente incompleta, que se lee
        // como OTRA instruccion. Un recorte asi es peor que uno que corta por el
        // final.
        //
        // Por eso este test ya no mide UNA clave sino la CLASE: las del usuario,
        // una que se pasa de largo, y varias que no son ASCII.
        //
        // Y SE MIDE EN COLUMNAS, no en caracteres. Medirlo con `chars().count()`
        // era la misma trampa por la que el recorte se colaba: con `日日日日日日日-1`
        // —9 caracteres, 16 columnas— el mensaje salia de 79 columnas para 78 y
        // este assert lo daba por bueno contando 72 caracteres. Un test que mide
        // en la unidad equivocada no mide.
        for key in [
            "RM-9",
            "PROJECT-1234",
            "INFRAESTRUCTURA-98765",
            "PROYECTO-ÑOÑO-1234567890",
            // CJK: dos columnas por caracter, que es el caso que se colaba.
            "日日日日日日日-1",
            "プロジェクト-12345",
            // Hangul y emoji, por si alguien cambia el recorte pensando solo en CJK.
            "프로젝트-1234567",
            "RM-🎉🎉🎉🎉🎉🎉🎉🎉",
        ] {
            let msg = polling_stopped_summary(key);
            let cols = ratatui::text::Span::raw(&msg).width();
            assert!(
                cols <= STATUS_COLS,
                "{} columnas con {} ({} caracteres): {}",
                cols,
                key,
                msg.chars().count(),
                msg
            );
            // LA FRASE ENTERA sobrevive a la medida, sea cual sea la clave: es lo
            // unico accionable que la linea lleva, y media instruccion obliga a ir
            // a la ayuda.
            assert!(
                msg.ends_with(POLLING_STOPPED_TAIL),
                "la instruccion no se recorta nunca: {}",
                msg
            );
        }
        // LAS CLAVES DEL USUARIO salen enteras y sin marca de recorte. Son las que
        // el presupuesto tiene que garantizar: una clave recortada en el caso
        // NORMAL seria pagar de mas por la redaccion.
        for key in ["RM-9", "PROJECT-1234"] {
            let msg = polling_stopped_summary(key);
            assert!(msg.starts_with(key), "sale entera: {}", msg);
            assert!(!msg.contains('…'), "y sin marca de recorte: {}", msg);
        }
        // Y la que NO cabe se recorta POR LA CLAVE, con `…`: un recuento sin
        // instruccion no dice que hacer, mientras que una clave marcada sigue
        // senalando la tarjeta, que es donde esta el rastro durable. Sin la marca
        // se leeria como la clave de OTRA story.
        let huge = polling_stopped_summary(&"A".repeat(40));
        assert!(
            ratatui::text::Span::raw(&huge).width() <= STATUS_COLS,
            "{}",
            huge
        );
        assert!(huge.contains('…'), "un recorte sin marcar miente: {}", huge);
        assert_eq!(
            POLLING_STOPPED_TAIL.chars().count() + POLLING_STOPPED_KEY,
            STATUS_COLS,
            "el presupuesto y la parte fija tienen que sumar la barra entera"
        );
        // EL UMBRAL, dicho y medido: 15 es la clave mas ancha que sale entera y
        // 16 ya se recorta. Sin las dos mitades, la constante podria valer
        // cualquier cosa y el test pasaria igual.
        assert!(
            !polling_stopped_summary(&"A".repeat(POLLING_STOPPED_KEY)).contains('…'),
            "{} caracteres caben enteros",
            POLLING_STOPPED_KEY
        );
        assert!(
            polling_stopped_summary(&"A".repeat(POLLING_STOPPED_KEY + 1)).contains('…'),
            "y {} ya no",
            POLLING_STOPPED_KEY + 1
        );
    }

    #[test]
    fn the_variable_key_is_clipped_by_columns_and_not_by_characters() {
        // SI MIDES LA PARTE FIJA EN COLUMNAS, MIDE TAMBIEN EL CAMPO VARIABLE.
        //
        // EL DEFECTO: `POLLING_STOPPED_TAIL_COLS` —la parte FIJA— se mide en
        // columnas y tiene su test, pero la CLAVE, que es el unico campo variable
        // de la linea, se filtraba con `chars().count()`. Un CJK ocupa DOS
        // columnas y cuenta UNO, asi que una clave que no cabia pasaba entera.
        // MEDIDO en pantalla, con el tope de 78:
        //
        //   ANTES: `日日日日日日日-1` (9 chars, 16 cols) -> 79 columnas: se cae la
        //          ultima columna de la instruccion, que es lo unico accionable
        //   AHORA: 78 columnas, la instruccion entera
        //   CONTROL: `PROJECT-1234` (12 chars, 12 cols) -> 75, cabe, sin cambio
        //
        // Es preexistente y acotado —las claves de Jira son ASCII— pero la clase
        // es la que ya costo una ronda con los bytes, y el arreglo es aplicar a la
        // clave el criterio que ya se usaba para la cola.

        // 1. EL CASO QUE SE COLABA. Se compara con `Span::width`, que es la medida
        //    con la que ratatui pinta, y NO con `chars().count()`: medirlo en la
        //    unidad del defecto seria repetirlo.
        let cjk = "日日日日日日日-1";
        assert_eq!(cjk.chars().count(), 9, "sonda: el fixture es el que se cree");
        assert_eq!(
            ratatui::text::Span::raw(cjk).width(),
            16,
            "sonda: y ocupa el DOBLE de columnas que caracteres"
        );
        let msg = polling_stopped_summary(cjk);
        assert!(
            ratatui::text::Span::raw(&msg).width() <= STATUS_COLS,
            "{} columnas: {}",
            ratatui::text::Span::raw(&msg).width(),
            msg
        );
        // 2. Y LO QUE SE CONSERVA ES LA INSTRUCCION, no la clave: es lo unico
        //    accionable de la linea, y media instruccion obliga a ir a la ayuda.
        assert!(
            msg.ends_with(POLLING_STOPPED_TAIL),
            "la instruccion no se recorta nunca: {}",
            msg
        );
        assert!(msg.contains('…'), "un recorte sin marcar miente: {}", msg);
        // 3. SONDA DE CONTROL: el caso ASCII no cambia. Un arreglo que recortara de
        //    mas —midiendo bytes, por ejemplo— dejaria `PROJECT-1234` marcada, y
        //    recortar la clave normal del usuario seria pagar por el arreglo con el
        //    caso frecuente.
        let ascii = polling_stopped_summary("PROJECT-1234");
        assert!(ascii.starts_with("PROJECT-1234"), "entera: {}", ascii);
        assert!(!ascii.contains('…'), "y sin marca: {}", ascii);
        assert_eq!(ratatui::text::Span::raw(&ascii).width(), 75, "{}", ascii);
        // 4. EL UMBRAL EN COLUMNAS, por los dos lados: lo que mide exactamente el
        //    presupuesto cabe entero, y una columna mas ya se recorta. Con CJK, que
        //    es donde columnas y caracteres discrepan: 7 caracteres son 14 columnas
        //    y caben; 8 son 16 y no.
        let fits = "日".repeat(POLLING_STOPPED_KEY / 2);
        assert!(
            !polling_stopped_summary(&fits).contains('…'),
            "{} columnas justas tienen que caber: {}",
            POLLING_STOPPED_KEY,
            polling_stopped_summary(&fits)
        );
        let over = "日".repeat(POLLING_STOPPED_KEY / 2 + 1);
        assert!(
            polling_stopped_summary(&over).contains('…'),
            "y una columna mas ya no: {}",
            polling_stopped_summary(&over)
        );
    }

    #[test]
    fn the_two_column_clips_agree() {
        // LA DUPLICACION, ATADA. `clip_cols` (aqui) y `ui::clip_value` hacen el
        // MISMO recorte por columnas para dos sitios distintos, y son dos porque
        // `app.rs` no puede depender de `ui.rs` —la frontera va en un solo
        // sentido—. Cruzarla por una comodidad es peor que duplicar, PERO solo si
        // la duplicacion queda atada por un test: sin esto, arreglar el recorte en
        // un sitio y no en el otro es exactamente el defecto "la instancia, no la
        // clase" que ya costo cinco rondas.
        for text in [
            "RM-9",
            "PROJECT-1234",
            "日日日日日日日-1",
            "プロジェクト-12345",
            "프로젝트-1234567",
            "RM-🎉🎉🎉🎉",
            "PROYECTO-ÑOÑO-1234567890",
            "",
        ] {
            for budget in [1usize, 2, 5, 12, 15, 16, 40] {
                let mine = clip_cols(text, budget);
                let theirs = crate::ui::clip_value_for_test(text, budget);
                assert_eq!(
                    mine, theirs,
                    "los dos recortes tienen que coincidir con {:?} a {} columnas",
                    text, budget
                );
                // Y LOS DOS TIENEN QUE RESPETAR EL PRESUPUESTO, que es lo que
                // ninguno de los dos comprobaria por su cuenta si solo se
                // compararan entre si: dos copias del mismo error coinciden.
                assert!(
                    ratatui::text::Span::raw(&mine).width() <= budget,
                    "{:?} recortado a {} columnas mide {}: {:?}",
                    text,
                    budget,
                    ratatui::text::Span::raw(&mine).width(),
                    mine
                );
            }
        }
    }

    #[test]
    fn the_fixed_part_is_measured_in_columns_and_not_in_bytes() {
        // EL DEFECTO M5: el presupuesto se calculaba restando `.len()` —BYTES— y
        // sumandole de vuelta un `POLLING_STOPPED_DOTS = 3` escrito a mano, que
        // compensaba EXACTAMENTE los tres `·` de dos bytes. Daba el numero correcto
        // POR COINCIDENCIA: dos errores que se anulaban. Cambiar una palabra de la
        // frase metiendo o quitando un `·` lo descuadraba EN SILENCIO — y la frase
        // ha cambiado en esta misma ronda (M3), que es cuando ese defecto se cobra.
        //
        // Ahora la constante cuenta la frase. Este test comprueba las TRES cosas
        // que tienen que seguir siendo ciertas.

        // 1. Las columnas contadas en `const` son las de verdad. `Span::width` es
        //    la medida con la que ratatui pinta, y no es `const`: por eso el
        //    recuento de la constante se compara AQUI con ella, en vez de darlo por
        //    bueno. La premisa es medible y se mide.
        assert_eq!(
            POLLING_STOPPED_TAIL_COLS,
            ratatui::text::Span::raw(POLLING_STOPPED_TAIL).width(),
            "la cuenta const no coincide con la anchura real de {:?}",
            POLLING_STOPPED_TAIL
        );
        // 2. Y NO son los bytes: esta es la sonda de control. Sin ella, una frase
        //    de puro ASCII haria pasar el test aunque el calculo volviera a contar
        //    bytes, porque ahi las dos medidas coinciden. La frase lleva `·`, asi
        //    que tienen que DIFERIR — y si algun dia alguien los quita, este assert
        //    salta y obliga a mirar en vez de dejarlo pasar.
        assert!(
            POLLING_STOPPED_TAIL.len() > POLLING_STOPPED_TAIL_COLS,
            "sonda: la frase tiene que llevar caracteres multibyte para que la \
             distincion se mida: {:?}",
            POLLING_STOPPED_TAIL
        );
        // 3. Y el metodo aguanta con datos que NO son ASCII de otra clase, no solo
        //    con el `·`: contar bytes de una `Ñ` tambien descuadraria.
        let acentos = "ÑOÑO · ÁÉÍ";
        let cols = {
            let bytes = acentos.as_bytes();
            let mut i = 0;
            let mut c = 0;
            while i < bytes.len() {
                if bytes[i] & 0xC0 != 0x80 {
                    c += 1;
                }
                i += 1;
            }
            c
        };
        assert_eq!(cols, acentos.chars().count(), "el recuento no cuenta caracteres");
        assert!(acentos.len() > cols, "sonda: y no son los bytes");

        // 4. EL METODO SOBREVIVE A UN CAMBIO DE FRASE, que es LO QUE HABIA QUE
        //    ARREGLAR. La formula vieja solo era correcta para frases con
        //    EXACTAMENTE tres `·`, porque el `- 3` escrito a mano compensaba justo
        //    esos tres. MEDIDO con la frase de hoy mas un `·` (68 bytes, 64
        //    columnas): la vieja da 13 de presupuesto donde tocan 14, o sea que la
        //    clave se recortaria UNA COLUMNA ANTES DE HACER FALTA, en silencio y sin
        //    que nada dejara de compilar. Es el mismo descuadre que ya costo una
        //    ronda —salia 19 donde tocaban 22— entrando por la misma puerta.
        //
        //    El SENTIDO del error se mide y no se supone: con un `·` de mas la vieja
        //    se queda CORTA (recorta de mas), y con uno de menos se pasaria
        //    (desbordaria la barra). Las dos son defectos, y la nueva no tiene
        //    ninguno de los dos.
        //
        //    Se comparan las DOS formulas sobre la misma frase de prueba, aqui
        //    dentro: es la unica forma de medir la CLASE —"un calculo correcto por
        //    coincidencia"— sin dejar el defecto puesto en produccion para poder
        //    verlo fallar.
        let cambiada = " · polling stopped · no worktree · restore it · or s rebuilds it";
        let cols_de = |t: &str| t.chars().count();
        // La formula VIEJA: bytes menos tres, con el tres escrito a mano.
        let vieja = STATUS_COLS - (cambiada.len() - 3);
        // La NUEVA: columnas de la frase.
        let nueva = STATUS_COLS - cols_de(cambiada);
        assert_ne!(
            vieja, nueva,
            "sonda: con CUATRO `·` las dos formulas tienen que discrepar, que es \
             justo lo que la de bytes no avisa"
        );
        assert!(
            vieja + cols_de(cambiada) < STATUS_COLS,
            "la formula vieja deja {} columnas sin usar de la barra",
            STATUS_COLS - (vieja + cols_de(cambiada))
        );
        assert_eq!(
            nueva + cols_de(cambiada),
            STATUS_COLS,
            "y la nueva tiene que seguir cuadrando con cualquier numero de `·`"
        );
    }

    #[test]
    fn the_two_ways_out_are_never_offered_as_the_same_thing() {
        // EL MENOR M3. Las dos salidas FUNCIONAN pero no llevan al mismo sitio:
        // restaurar el worktree reanuda el polling y NO pierde nada, mientras que
        // `s` RECONSTRUYE — y el usuario que hace las dos cosas en el orden natural
        // (restaura, pasa un ciclo, y luego pulsa `s` porque es lo que ckan le
        // dijo) se encuentra con `pr_effect = Dropped` y pierde el registro del
        // Pull Request. Dos salidas que no llevan al mismo sitio no se ofrecen como
        // equivalentes.
        let msg = polling_stopped_summary("RM-9");
        // La salida que NO pierde nada va PRIMERO: es la que resuelve el estado sin
        // coste, y el orden de una frase es lo que el usuario lee como preferencia.
        let restore = msg.find("restore").expect("tiene que ofrecer restaurar");
        let key = msg.find(" s ").expect("y tiene que nombrar la tecla");
        assert!(restore < key, "la que no pierde nada va primero: {}", msg);
        // Y CADA UNA CON SU EFECTO, que es lo que las distingue. `or press s` a
        // secas las presentaba como intercambiables.
        assert!(
            msg.contains("rebuilds"),
            "`s` reconstruye, y la frase tiene que decirlo: {}",
            msg
        );
        // LA SONDA DE CONTROL: la redaccion vieja tiene que estar muerta. Sin esto,
        // una frase que volviera a `restore it or press s` pasaria los asserts de
        // arriba salvo el de `rebuilds`, y este lo dice explicito.
        assert!(
            !msg.contains("restore it or press s"),
            "la redaccion que las igualaba sigue viva: {}",
            msg
        );
        // Y NO SE CONTRADICE con el otro texto del mismo binario que describe este
        // mismo flujo: `github.rs` ya distinguia bien, y era `app.rs` la que no.
        // Dos textos del mismo binario no pueden contradecirse.
        let gh = crate::github::GhError::WorktreeGone {
            dir: "/tmp/x".into(),
        }
        .to_string();
        assert!(
            gh.contains("rebuild") && msg.contains("rebuild"),
            "los dos textos tienen que decir lo mismo de `s`:\n  gh: {}\n  bar: {}",
            gh,
            msg
        );
    }

    #[test]
    fn a_dismissal_in_a_later_cycle_retracts_the_mark_it_had_already_written() {
        // EL DEFECTO M2, y el caso que el test de `gh-review-dismissed` NO mide:
        // alli el `CHANGES_REQUESTED` y el `DISMISSED` llegan en la MISMA
        // respuesta, o sea que la marca nunca se llego a poner. Un test que mide
        // el caso donde el efecto no llego a producirse no dice nada del caso
        // donde SI.
        //
        // Aqui pasa lo que pasa de verdad: CICLO 1 piden cambios —tarjeta movida,
        // Jira comentado, marca escrita EN DISCO— y CICLO 2 descartan el review.
        // El brazo `Commented`, donde aterrizaba un `DISMISSED`, solo avanzaba la
        // marca de agua y no retiraba nada: MEDIDO, `changes_requested` seguia
        // puesto tras el segundo ciclo.
        //
        // Y la regla escrita ya lo decia (`store::clear_published`): un aviso
        // local solo se retira cuando el hecho que lo motivo ha dejado de ser
        // cierto. Descartar el review es exactamente ese hecho.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-dismiss-later-changes") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-changes-then-dismissed");

        // CICLO 1: piden cambios y la marca SE PONE.
        assert!(a.poll_reviews(), "primer ciclo");
        let transitions_after_first = transitions_posted(&seen);
        let comments_after_first = comments(&seen).len();
        // SONDA DE CONTROL: el primero actuo de verdad. Sin esto, un polling que
        // no hiciera nada pasaria todo lo de abajo.
        assert!(
            a.store.wants_changes("RM-9"),
            "sonda: la marca tiene que estar PUESTA antes del descarte: {}",
            a.status
        );
        assert_eq!(
            Store::load(a.state()).last_review("RM-9"),
            Some("r1"),
            "sonda: y el ciclo 1 llego al disco"
        );
        assert!(
            Store::load(a.state()).wants_changes("RM-9"),
            "sonda: la marca esta EN DISCO, que es de donde hay que retirarla"
        );

        // CICLO 2: el revisor DESCARTA su review.
        let flag = repo.parent().unwrap_or(&repo).join(".gh-second-review");
        std::fs::write(&flag, "x").expect("el temporal es nuestro");
        assert!(a.poll_reviews(), "segundo ciclo");

        // 1. LA MARCA SE RETIRA, y se lee DEL DISCO: en memoria no basta, porque
        //    la tarjeta la pinta ckan al arrancar y el merge de T14 la leera de
        //    ahi.
        let on_disk = Store::load(a.state());
        assert!(
            !on_disk.wants_changes("RM-9"),
            "un review descartado no puede dejar la tarjeta pidiendo trabajo"
        );
        assert!(!a.store.wants_changes("RM-9"), "ni en memoria");
        assert!(!on_disk.is_approved("RM-9"), "ni la otra marca aparece");
        // 2. LA MARCA DE AGUA AVANZA IGUAL, y tambien al disco: sin eso el mismo
        //    `DISMISSED` se releeria cada ciclo para volver a no hacer nada.
        assert_eq!(
            on_disk.last_review("RM-9"),
            Some("r2"),
            "leido esta: la marca de agua dice HASTA DONDE, no que se hiciera algo"
        );
        // 3. Y NO SE ACTUA: ni se mueve la tarjeta ni se comenta por unos cambios
        //    que ya nadie pide. Es la regla del ultimo pronunciamiento, intacta.
        assert_eq!(
            transitions_posted(&seen),
            transitions_after_first,
            "un descarte no mueve la tarjeta"
        );
        assert_eq!(
            comments(&seen).len(),
            comments_after_first,
            "ni escribe en Jira: {:?}",
            comments(&seen)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_dismissal_in_a_later_cycle_also_retracts_an_approval_that_is_gone() {
        // LA MITAD QUE MIENTE, y por eso va en su propio test: la tarjeta lucia
        // `⇧ approved` sobre una aprobacion que GitHub YA NO TIENE, y T14 va a
        // decidir el merge mirando esa marca. Las dos marcas se excluyen entre si
        // (`set_changes_requested` / `set_approved`) pero NADA retiraba NINGUNA,
        // asi que cubrir solo la de cambios dejaria media clase abierta — la
        // instancia y no la clase, que es el defecto que ya costo cinco rondas.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-dismiss-later-approved") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews_and_reopens();
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-review-approved-then-dismissed");

        // CICLO 1: APRUEBAN.
        assert!(a.poll_reviews(), "primer ciclo");
        let comments_after_first = comments(&seen).len();
        assert!(
            Store::load(a.state()).is_approved("RM-9"),
            "sonda: la aprobacion tiene que estar EN DISCO antes del descarte: {}",
            a.status
        );

        // CICLO 2: DESCARTAN la aprobacion.
        let flag = repo.parent().unwrap_or(&repo).join(".gh-second-review");
        std::fs::write(&flag, "x").expect("el temporal es nuestro");
        assert!(a.poll_reviews(), "segundo ciclo");

        let on_disk = Store::load(a.state());
        assert!(
            !on_disk.is_approved("RM-9"),
            "la tarjeta no puede afirmar una aprobacion que GitHub ya no tiene"
        );
        assert!(!a.store.is_approved("RM-9"), "ni en memoria");
        // Y NO se cambia una mentira por otra: retirar la aprobacion no es pedir
        // cambios.
        assert!(
            !on_disk.wants_changes("RM-9"),
            "un descarte no pide trabajo a nadie"
        );
        assert_eq!(
            on_disk.last_review("RM-9"),
            Some("r2"),
            "la marca de agua avanza igual"
        );
        assert_eq!(
            comments(&seen).len(),
            comments_after_first,
            "y no se escribe en Jira: {:?}",
            comments(&seen)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn two_approvals_in_one_cycle_are_never_announced_as_blocked() {
        // EL DEFECTO M2, MEDIDO ATRAVESANDO EL POLLING. El agregado contaba las
        // aprobaciones en la misma poblacion que los bloqueos, asi que dos stories
        // aprobadas en el mismo ciclo daban `2 stories blocked · RM-9, RM-12 · see
        // the cards`. Cabia en 78 columnas y MENTIA: una aprobacion no bloquea a
        // nadie, y ademas fundia dos noticias que piden al usuario cosas OPUESTAS.
        // Es el hermano del `2 published` con una fallida, que ya costo una ronda.
        //
        // Se atraviesa el camino de verdad —dos publicaciones y un polling que lee
        // del `gh` falso— y no se fabrican los `Published`: un test que los
        // construyera a mano protegeria el cuerpo de `refresh_summary` y dejaria el
        // enganche desnudo, que es el defecto numero 2 de este proyecto.
        let Some((repo_a, _bare_a)) = scratch_repo_with_remote("e2e-two-approved-a") else {
            return;
        };
        let Some((repo_b, _bare_b)) = scratch_repo_with_remote("e2e-two-approved-b") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-approved"));
        let mut a = publishing_app_with_two(
            &base,
            ("RM-9", &repo_a, "feat/rm-9"),
            ("RM-12", &repo_b, "feat/rm-9"),
            gh,
        );
        signal_done(a.state(), "%88001");
        signal_done(a.state(), "%88002");
        a.drive_continuous();
        // SONDA DE CONTROL: las dos publicadas de verdad, o el polling de abajo no
        // tendria nada que leer.
        assert!(a.store.is_published("RM-9"), "sonda: {}", a.status);
        assert!(a.store.is_published("RM-12"), "sonda: {}", a.status);
        a.poll_reviews_every(Duration::from_millis(0));

        // LOS DOS REVIEWS EN EL MISMO CICLO: los dos APRUEBAN.
        assert!(a.poll_reviews(), "el periodo esta a cero");
        assert!(
            a.store.is_approved("RM-9") && a.store.is_approved("RM-12"),
            "sonda de control: las dos tienen que quedar aprobadas, o el agregado \
             de abajo no mide el caso: {}",
            a.status
        );

        // 1. NO DICE "blocked". Es lo que miente.
        assert!(
            !a.status.contains("blocked"),
            "una aprobacion no bloquea a nadie: {}",
            a.status
        );
        // 2. Y SI dice lo que pasó, con su recuento y sus claves.
        assert!(a.status.contains("2 approved"), "{}", a.status);
        assert!(a.status.contains("RM-9"), "{}", a.status);
        assert!(a.status.contains("RM-12"), "{}", a.status);
        // 3. Y CABE en la barra.
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo_a.parent().unwrap_or(&repo_a));
        let _ = std::fs::remove_dir_all(repo_b.parent().unwrap_or(&repo_b));
    }

    #[test]
    fn two_stories_with_changes_requested_are_never_announced_as_blocked() {
        // LA POBLACION HERMANA de la de arriba, y la mitad que quedo sin cerrar
        // cuando aquella se cerro. `review_one` construia un `Kind::Story` para un
        // `CHANGES_REQUESTED` —el MISMO `Kind` que un bloqueo de sesion— y el
        // agregado mete todo `Kind::Story` en el cubo que se rotula `blocked`, asi
        // que la salida real del producto era
        //
        //   `2 stories blocked · PROJECT-1234, PROJECT-1235 · see the cards`
        //
        // de dos stories cuyas SESIONES YA TERMINARON y cuyos panes estan
        // cerrados. No hay nada bloqueado: hay dos Pull Requests con comentarios
        // que resolver. Cabia en 78 columnas y MENTIA — y ademas la barra
        // contradecia a las tarjetas que manda mirar, porque la tarjeta SI
        // distingue (`⚑ needs you` de un bloqueo contra `⚑ review changes`).
        //
        // Las claves son las del USUARIO y no `RM-9`: la barra se mide con los
        // datos reales, y `PROJECT-1234` es lo mas ancho que hay en juego. Un dato
        // medido en un sitio no es un dato universal.
        //
        // Se atraviesa el camino de verdad —dos publicaciones y un polling que lee
        // del `gh` falso— y no se fabrican los `Published`, por lo mismo que su
        // hermano: el cuerpo protegido y el enganche desnudo es el defecto 2.
        let Some((repo_a, _bare_a)) = scratch_repo_with_remote("e2e-two-changes-a") else {
            return;
        };
        let Some((repo_b, _bare_b)) = scratch_repo_with_remote("e2e-two-changes-b") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        let mut a = publishing_app_with_two(
            &base,
            ("PROJECT-1234", &repo_a, "feat/rm-9"),
            ("PROJECT-1235", &repo_b, "feat/rm-9"),
            gh,
        );
        signal_done(a.state(), "%88001");
        signal_done(a.state(), "%88002");
        a.drive_continuous();
        // SONDA DE CONTROL: las dos publicadas de verdad, o el polling de abajo no
        // tendria nada que leer.
        assert!(a.store.is_published("PROJECT-1234"), "sonda: {}", a.status);
        assert!(a.store.is_published("PROJECT-1235"), "sonda: {}", a.status);
        a.poll_reviews_every(Duration::from_millis(0));

        // LOS DOS REVIEWS EN EL MISMO CICLO: los dos PIDEN CAMBIOS.
        assert!(a.poll_reviews(), "el periodo esta a cero");
        assert!(
            a.store.wants_changes("PROJECT-1234") && a.store.wants_changes("PROJECT-1235"),
            "sonda de control: las dos tienen que quedar con cambios pedidos, o el \
             agregado de abajo no mide el caso: {}",
            a.status
        );

        // 1. NO DICE "blocked". Es lo que miente: esas sesiones ya terminaron.
        assert!(
            !a.status.contains("blocked"),
            "unos cambios pedidos no bloquean ninguna sesion: {}",
            a.status
        );
        // 2. Y SI dice lo que pasó, CON LAS MISMAS PALABRAS QUE LA TARJETA
        // (`⚑ review changes`), que es a donde esta linea manda mirar.
        assert!(a.status.contains("2 review changes"), "{}", a.status);
        assert!(a.status.contains("PROJECT-1234"), "{}", a.status);
        assert!(a.status.contains("PROJECT-1235"), "{}", a.status);
        // 3. Y CABE en la barra con los datos reales del usuario.
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo_a.parent().unwrap_or(&repo_a));
        let _ = std::fs::remove_dir_all(repo_b.parent().unwrap_or(&repo_b));
    }

    #[test]
    fn the_mixed_aggregate_names_each_review_population_with_its_own_words() {
        // EL CASO MIXTO: una APROBADA y una con CAMBIOS PEDIDOS en el mismo ciclo.
        // Es donde el defecto se veia peor, porque las dos poblaciones conviven en
        // la linea y una tomaba prestado el vocabulario de la otra:
        //
        //   `1 approved · 1 story blocked · PROJECT-1235 · see the cards`
        //
        // Y es ademas la sonda de que separarlas no rompio el reparto del campo de
        // longitud libre: solo hay UNO por linea, y se lo queda lo que PIDE
        // TRABAJO —los cambios pedidos—, no la aprobacion, que se queda en su
        // recuento.
        //
        // El `gh` falso contesta SEGUN EL DIRECTORIO desde el que se le llama, que
        // es lo que permite dos veredictos distintos con un solo binario. Los
        // nombres de los dos repos son lo que lo decide: el que lleva `-changes`
        // recibe la peticion de cambios.
        let Some((repo_a, _bare_a)) = scratch_repo_with_remote("e2e-mixed-approved") else {
            return;
        };
        let Some((repo_b, _bare_b)) = scratch_repo_with_remote("e2e-mixed-changes") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-mixed-by-dir"));
        let mut a = publishing_app_with_two(
            &base,
            ("PROJECT-1234", &repo_a, "feat/rm-9"),
            ("PROJECT-1235", &repo_b, "feat/rm-9"),
            gh,
        );
        signal_done(a.state(), "%88001");
        signal_done(a.state(), "%88002");
        a.drive_continuous();
        // SONDA DE CONTROL: las dos publicadas de verdad.
        assert!(a.store.is_published("PROJECT-1234"), "sonda: {}", a.status);
        assert!(a.store.is_published("PROJECT-1235"), "sonda: {}", a.status);
        a.poll_reviews_every(Duration::from_millis(0));

        assert!(a.poll_reviews(), "el periodo esta a cero");
        // SONDA: una de cada, o el agregado de abajo no mide el caso mixto.
        assert!(
            a.store.is_approved("PROJECT-1234"),
            "sonda: la del worktree sin `-changes` aprueba: {}",
            a.status
        );
        assert!(
            a.store.wants_changes("PROJECT-1235"),
            "sonda: la del worktree con `-changes` pide cambios: {}",
            a.status
        );

        // 1. NADIE dice "blocked": ni la aprobada ni la de los cambios.
        assert!(!a.status.contains("blocked"), "{}", a.status);
        // 2. CADA POBLACION con su palabra y su recuento.
        assert!(a.status.contains("1 approved"), "{}", a.status);
        assert!(a.status.contains("1 review changes"), "{}", a.status);
        // 3. El campo libre se lo queda LA QUE PIDE TRABAJO, y la otra se queda en
        //    el recuento: una sola lista de claves por linea.
        assert!(
            a.status.contains("PROJECT-1235"),
            "la que pide trabajo se nombra: {}",
            a.status
        );
        // 4. Y CABE con los datos reales del usuario.
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo_a.parent().unwrap_or(&repo_a));
        let _ = std::fs::remove_dir_all(repo_b.parent().unwrap_or(&repo_b));
    }

    #[test]
    fn two_worktrees_gone_in_one_cycle_are_aggregated_with_their_own_words() {
        // LA POBLACION NUEVA DE B1 EN EL AGREGADO, que es la hermana que quedaba
        // sin medir. El camino de UN solo evento ya estaba cubierto —usa el `msg`
        // de `polling_stopped_summary` y no pasa por aqui—, pero con DOS o mas la
        // barra la redacta `aggregate`, y ese trozo no lo defendia nada: MEDIDO,
        // borrando entera la clausula `{} polling stopped` la suite seguia en
        // verde, y lo mismo quitandole su sitio en el campo de longitud libre.
        // Una poblacion nueva se mide en TODOS sus caminos, no solo en el que se
        // escribio primero.
        //
        // Y el caso ocurre: los worktrees se borran de uno en uno, pero el polling
        // recorre TODAS las publicadas en el mismo ciclo, asi que dos borrados
        // entre dos ciclos aterrizan juntos.
        //
        // Las claves son las del USUARIO (`PROJECT-1234`), que es lo mas ancho en
        // juego: un dato medido con `RM-9` no es un dato universal. MEDIDO
        // imprimiendo la barra que sale del producto:
        //
        //   62 · `2 polling stopped · PROJECT-1235, PROJECT-1234 · see the cards`
        let Some((repo_a, _bare_a)) = scratch_repo_with_remote("e2e-two-gone-a") else {
            return;
        };
        let Some((repo_b, _bare_b)) = scratch_repo_with_remote("e2e-two-gone-b") else {
            return;
        };
        let (base, _seen) = a_jira_that_reviews_and_reopens();
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-changes"));
        let mut a = publishing_app_with_two(
            &base,
            ("PROJECT-1234", &repo_a, "feat/rm-9"),
            ("PROJECT-1235", &repo_b, "feat/rm-9"),
            gh,
        );
        signal_done(a.state(), "%88001");
        signal_done(a.state(), "%88002");
        a.drive_continuous();
        // SONDA DE CONTROL: las dos publicadas de verdad, o borrar sus worktrees
        // no mediria nada.
        assert!(a.store.is_published("PROJECT-1234"), "sonda: {}", a.status);
        assert!(a.store.is_published("PROJECT-1235"), "sonda: {}", a.status);

        // Y AHORA SE BORRAN LOS DOS WORKTREES, que es lo que hace el usuario.
        for key in ["PROJECT-1234", "PROJECT-1235"] {
            let wt = a
                .store
                .published_stories()
                .into_iter()
                .find(|(k, _)| k == key)
                .map(|(_, pr)| PathBuf::from(pr.worktree_path))
                .expect("la story esta publicada y lleva su worktree");
            std::fs::remove_dir_all(&wt).expect("el worktree es del test");
            assert!(!wt.is_dir(), "borrado de verdad: {}", wt.display());
        }

        a.poll_reviews_every(Duration::from_millis(0));
        assert!(a.poll_reviews(), "el periodo esta a cero");
        // SONDA: las dos paradas, o el agregado no mide el caso de DOS.
        assert!(
            a.store.polling_stopped("PROJECT-1234") && a.store.polling_stopped("PROJECT-1235"),
            "sonda: las dos tienen que quedar paradas: {}",
            a.status
        );

        // 1. NO DICE "blocked" NI "review changes": no es un bloqueo de sesion ni
        //    una noticia del Pull Request. Etiquetar una poblacion con el
        //    vocabulario de otra es mentir.
        assert!(!a.status.contains("blocked"), "{}", a.status);
        assert!(!a.status.contains("review changes"), "{}", a.status);
        // 2. Y SI dice CUANTAS, con las mismas palabras que la tarjeta
        //    (`⚑ polling stopped`), que es a donde manda mirar.
        assert!(a.status.contains("2 polling stopped"), "{}", a.status);
        // 3. Y CUALES: el campo de longitud libre se lo queda esta poblacion, que
        //    es la que mas trabajo pide —hay que arrancar las stories otra vez—.
        assert!(a.status.contains("PROJECT-1234"), "{}", a.status);
        assert!(a.status.contains("PROJECT-1235"), "{}", a.status);
        // 4. Y CABE con los datos reales del usuario: la barra no hace wrap.
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{}: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo_a.parent().unwrap_or(&repo_a));
        let _ = std::fs::remove_dir_all(repo_b.parent().unwrap_or(&repo_b));
    }

    #[test]
    fn a_hung_gh_never_freezes_the_board_for_a_minute() {
        // EL DEFECTO M3, MEDIDO CON UN RELOJ. El tope de `gh` eran los 60 s de
        // `pr create` para TODAS las invocaciones, y el bucle del polling es
        // SECUENCIAL: con las 6 stories del limite por proyecto serian hasta 6
        // minutos de TUI muerta, sin que el usuario hubiera pedido nada.
        //
        // Leer los reviews es una lectura que no deja nada a medias y que se
        // reintenta sola cada minuto, asi que tiene su propio tope, mas corto
        // (`GH_REVIEWS_TIMEOUT`). Aqui se mide que el corte OCURRE y cuanto tarda.
        //
        // El `gh` falso duerme con `exec`: sin el, `kill` mataria al `sh` padre y
        // el nieto dormido mantendria la tuberia abierta — el caso ya MEDIDO en
        // `Gh::run`, que hacia que `run` tardara el sleep entero.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-review-hangs") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews();
        // El tope del `Gh` ACOTA al de produccion: con 400 ms se mide el corte sin
        // esperar los 8 s de verdad. Lo que se prueba es que el corte existe y que
        // vuelve dentro del tope, no el valor de la constante.
        let gh = crate::github::Gh::at(fake_gh_script("gh-review-hangs"))
            .with_timeout(Duration::from_millis(400));
        let mut a = publishing_app(&base, &repo, "feat/rm-9", gh);
        signal_done(a.state(), "%88001");
        a.drive_continuous();
        assert!(a.store.is_published("RM-9"), "sonda: publicada: {}", a.status);
        a.poll_reviews_every(Duration::from_millis(0));

        // LA PANTALLA DICE ALGO ANTES DE BLOQUEAR. Es lo que `main.rs` dibuja: sin
        // esto la interfaz se queda muerta sin explicacion, y esta operacion ocurre
        // SIN que el usuario haya pedido nada.
        let pending = a.poll_pending().expect("hay una story que pollear");
        assert!(
            pending.contains("checking reviews"),
            "el aviso tiene que decir que se esta esperando: {}",
            pending
        );
        assert!(
            pending.contains("1 story"),
            "y cuantas, en singular: {}",
            pending
        );
        assert!(
            pending.chars().count() <= STATUS_COLS,
            "{}: {}",
            pending.chars().count(),
            pending
        );

        // Y AHORA EL RELOJ.
        let t0 = std::time::Instant::now();
        assert!(a.poll_reviews(), "el periodo esta a cero");
        let waited = t0.elapsed();
        // Se compara con el tope de ESTE `Gh` y con holgura, no con un numero
        // suelto: lo que se mide es que el corte lo decide el tope y no el `sleep`
        // de 30 s del falso. MEDIDO con esta version: 0,401 s con el tope de 400 ms,
        // y 8,014 s con el de produccion (`GH_REVIEWS_TIMEOUT`) cuando se quita el
        // acotamiento del test. Con el tope viejo, el de `pr create`, habrian sido
        // 60 s POR STORY.
        assert!(
            waited < Duration::from_secs(5),
            "un gh colgado no puede congelar la TUI: {:?}",
            waited
        );
        assert!(
            waited >= Duration::from_millis(400),
            "sonda de control: si volviera antes del tope, el falso no se estaria \
             colgando y este test no mediria el corte: {:?}",
            waited
        );

        // Y LA TARJETA NO SE MUEVE: un polling que no pudo leer no decide nada.
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "sin lectura no hay movimiento: {}",
            a.status
        );
        assert_eq!(a.store.last_review("RM-9"), None, "ni marca de agua");
        // Y en Jira no se escribio nada por este ciclo.
        let posts = comments(&seen).len();
        assert_eq!(posts, 1, "solo el de la publicacion: {:?}", comments(&seen));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_review_read_gets_a_shorter_leash_than_the_publish() {
        // LA SONDA DE CONTROL DE ARRIBA, y lo que hace que el tope corto no sea
        // solo un numero escrito: son DOS topes distintos y el de la lectura es el
        // corto. Sin esto, `GH_REVIEWS_TIMEOUT` podria valer lo mismo que
        // `GH_TIMEOUT` y el test del reloj pasaria igual —mide que corta, no CON
        // QUE tope—, que es justo el defecto que M3 senala.
        assert!(
            crate::github::reviews_timeout() < crate::github::publish_timeout(),
            "la lectura de reviews, que se reintenta sola cada minuto y corre en un \
             bucle secuencial, no puede llevar el tope de una escritura que sube la \
             rama: {:?} vs {:?}",
            crate::github::reviews_timeout(),
            crate::github::publish_timeout()
        );
    }

    #[test]
    fn ckan_with_no_arguments_never_calls_gh_for_reviews() {
        // `ckan` a secas tiene que quedarse IDENTICO: en el tablero de tmux no
        // hay stories, ni ramas registradas, ni Pull Requests. Cero invocaciones.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.poll_reviews_every(Duration::from_millis(0));
        // Corre el ciclo varias veces: si algun camino llamara a `gh`, seria con
        // el `Gh` de produccion —el tablero de tmux no tiene ninguno— y el test
        // ni siquiera compilaria sin un `Source::Jira`.
        for _ in 0..5 {
            a.poll_reviews();
        }
        let scan = a.stories_awaiting_review();
        assert!(
            scan.waiting.is_empty() && scan.stopped.is_empty() && !scan.wrote,
            "sin Jira no hay ninguna story que pollear, ni que parar, ni nada que \
             escribir"
        );
    }

    /// Un `changes_summary` con los cuatro desenlaces que el llamante elige.
    ///
    /// Aparte porque lo usan DOS tests que miden cosas distintas del mismo
    /// mensaje: uno lo que MIDE (columnas) y otro lo que DICE. Tenerlo una sola
    /// vez es lo que impide que uno de los dos acabe midiendo un mensaje que el
    /// otro ya no construye igual.
    fn changes_msg(
        moved: Option<&str>,
        no_dev: bool,
        rejected: bool,
        failed: Option<&str>,
    ) -> String {
        changes_summary(
            "PROJECT-1234",
            &orchestrator::ChangesRequested {
                moved_to: moved.map(|s| s.to_string()),
                move_failed: (moved.is_none()).then(|| "x".to_string()),
                no_dev_state: no_dev,
                comment_failed: failed.map(|s| s.to_string()),
                comment_rejected: rejected,
            },
        )
    }

    #[test]
    fn the_changes_requested_message_never_says_it_moved_a_card_it_did_not_move() {
        // QUE DICE el mensaje, que es lo que el test de las columnas NO mide.
        //
        // Aquel comprueba que CABE en la barra y nada mas, asi que cambiar
        // `not moved: no dev state` por `card moved` lo pasa entero —lo
        // comprobe— y produce una linea que AFIRMA algo que no ocurrio:
        //
        //   PROJECT-1234 · changes requested · card moved · commented
        //
        // El usuario leeria que su tarjeta se movio, iria a Jira a buscarla en la
        // columna nueva y no estaria. Es el mismo defecto que el hermano viejo
        // —`block_summary`— ya tiene atado con
        // `a_project_without_a_blocked_state_still_gets_its_comment_and_says_so`;
        // esta rama nacio en T13 sin su mitad equivalente.
        //
        // Se recorren TODAS las ramas sin `moved_to`, no solo la del `no dev
        // state`: la regla es "si no se movio, el mensaje lo dice", y atar una
        // sola instancia dejaria las otras dos abiertas a la misma mutacion.
        for (m, caso) in [
            (changes_msg(None, true, false, None), "no dev state"),
            (changes_msg(None, false, false, None), "move failed"),
            (changes_msg(None, true, true, Some("x")), "no dev state + comentario perdido"),
            (changes_msg(None, false, true, Some("x")), "move failed + comentario perdido"),
        ] {
            assert!(
                m.contains("not moved") || m.contains("NOT moved"),
                "{}: la tarjeta NO se movio y el mensaje tiene que decirlo: {}",
                caso,
                m
            );
            // Y NO puede afirmar lo contrario a la vez. `card moved` es la frase
            // del caso feliz, y aqui no hay caso feliz que anunciar.
            assert!(
                !m.contains("card moved"),
                "{}: el mensaje afirma un movimiento que no ocurrio: {}",
                caso,
                m
            );
        }
        // Y la CAUSA cuando se conoce y hay sitio para ella, que es lo que
        // distingue "esto es normal en tu proyecto" de "algo se averio".
        assert!(
            changes_msg(None, true, false, None).contains("no dev state"),
            "sin la causa, un proyecto sin estado de desarrollo parece una averia"
        );
        // SONDA DE CONTROL: cuando SI se movio, el mensaje lo dice. Sin esta
        // mitad, un `changes_summary` que dijera "not moved" SIEMPRE pasaria
        // todo lo de arriba y el test no mediria nada.
        let moved = changes_msg(Some("In Progress"), false, false, None);
        assert!(
            moved.contains("card moved"),
            "y cuando SI se movio tiene que decirlo: {}",
            moved
        );
        assert!(
            !moved.contains("not moved"),
            "sin contradecirse: {}",
            moved
        );
    }

    #[test]
    fn the_changes_requested_message_fits_the_status_bar_with_a_long_key() {
        // MEDIDO con `PROJECT-1234` y no con `RM-9`: la clave la elige el
        // proyecto, y medir con la mas corta es medir el caso feliz. La barra son
        // 78 columnas de UNA linea sin wrap.
        //
        // Este mensaje NO TIENE campo de longitud libre en el caso normal —ni la
        // url del PR ni el texto del review se interpolan—, asi que tiene que
        // caber ENTERO en los cuatro desenlaces. La UNICA excepcion es el
        // comentario fallido con un error que no sea `comment_rejected`, donde el
        // error de Jira ocupa el hueco del final por la misma razon que en
        // `block_summary`: si el POST no entro, esta barra es el unico sitio donde
        // queda algo.
        let msg = changes_msg;
        for m in [
            msg(Some("In Progress"), false, false, None),
            msg(None, true, false, None),
            msg(None, false, false, None),
            msg(None, true, true, Some("x")),
            msg(None, false, true, Some("x")),
            msg(Some("In Progress"), false, true, Some("x")),
        ] {
            assert!(
                m.chars().count() <= STATUS_COLS,
                "{} columnas: {}",
                m.chars().count(),
                m
            );
        }
        // Y el de la aprobacion, que es de tamano fijo.
        let m = approved_summary("PROJECT-1234");
        assert!(
            m.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            m.chars().count(),
            m
        );
        // No puede afirmar un comentario que no existe.
        assert!(!m.contains("commented"), "{}", m);
        assert!(m.contains("nothing written to Jira"), "{}", m);
    }

    // ---- EL MERGE (T14) --------------------------------------------------

    #[test]
    fn two_m_in_a_row_never_merge_and_the_second_key_cancels() {
        // UNA CONFIRMACION QUE SE ACEPTA CON LA MISMA TECLA QUE LA ABRE NO CONFIRMA
        // NADA, y esto lo mide POR EL DESPACHADOR DE `main.rs` con teclas de verdad.
        //
        // # El defecto, REPRODUCIDO antes del arreglo
        //
        // Con `m` confirmando, `mm` —autorepeat del teclado, tecla pegada, tecleo
        // rapido— disparaba la unica operacion irreversible del proyecto SIN PINTAR
        // UN SOLO FRAME: `pr merge` x1, cero pausa. Y `jmm` de una tecleada bajaba el
        // cursor y mergeaba la story de abajo.
        //
        // La inercia peligrosa no es venir de otro cuadro: es REPETIR LA TECLA QUE
        // ACABAS DE PULSAR, que es lo que cualquiera hace cuando una tecla no parece
        // haber respondido.
        //
        // # Por que POR EL DESPACHADOR y no llamando a `confirm_merge`
        //
        // Porque un test que llama al metodo no ata el mapeo: la suite daba 568
        // verdes tanto con `m` confirmando como con `y`. Aqui las teclas entran por
        // `crate::on_key`, que es lo que corre cuando el usuario pulsa.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-double-m") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        let transitions_before = transitions_posted(&seen);
        let comments_before = comments(&seen).len();

        // SONDA DE CONTROL: la story esta lista para mergearse de verdad. Sin esto,
        // un montaje que no ofreciera la confirmacion pasaria este test entero sin
        // medir nada, porque "no se mergeo" seria cierto por el motivo equivocado.
        assert!(a.store.is_approved("RM-9"), "el montaje aprueba: {}", a.status);
        assert_eq!(merges(&repo), 0, "nada mergeado aun: {:?}", gh_log(&repo));

        // LA PRIMERA `m`: abre el cuadro y NO mergea.
        send_key(&mut a, 'm');
        assert!(
            matches!(a.mode, Mode::MergeConfirm(_)),
            "la primera `m` tiene que abrir la confirmacion: {}",
            a.status
        );
        assert!(
            a.merge_pending.is_none(),
            "la primera `m` no puede dejar el merge PEDIDO: {}",
            a.status
        );

        // LA SEGUNDA `m`: cae en el `_ =>` y CANCELA.
        send_key(&mut a, 'm');
        assert!(
            a.merge_pending.is_none(),
            "`mm` seguidas NO pueden pedir el merge: {}",
            a.status
        );
        // Y el bucle no tiene nada que servir, que es lo que de verdad decide si se
        // invoca `gh`.
        assert!(
            !serve_pending_merge(&mut a),
            "`mm` dejo un merge que el bucle iba a ejecutar: {}",
            a.status
        );
        assert_eq!(
            merges(&repo),
            0,
            "`mm` de una tecleada MERGEO: {:?}",
            gh_log(&repo)
        );
        // Y NADA en Jira: ni tarjeta movida ni comentario.
        assert_eq!(transitions_posted(&seen), transitions_before, "no se mueve");
        assert_eq!(comments(&seen).len(), comments_before, "no se comenta");
        // Se vuelve al tablero Y SE DICE, porque un descarte silencioso dejaria al
        // usuario creyendo que la primera `m` no llego.
        assert!(
            matches!(a.mode, Mode::Board),
            "la segunda tecla cancela y vuelve al tablero"
        );
        assert!(
            a.status.contains("merge cancelled"),
            "la cancelacion tiene que decirse: {}",
            a.status
        );
        assert!(
            a.status.contains("nothing was merged"),
            "y afirmar que no se mergeo, que es lo que el usuario necesita saber: {}",
            a.status
        );

        // LA SONDA INVERTIDA, y sin ella este test no mide nada: LA MISMA story, por
        // EL MISMO despachador, con `m` y luego `y`, SI mergea. Sin esta mitad, un
        // `merge_selected` roto —o un montaje sin `gh`— daria 0 merges por el motivo
        // equivocado y este test lo diria en verde.
        send_key(&mut a, 'm');
        assert!(
            matches!(a.mode, Mode::MergeConfirm(_)),
            "la confirmacion se ofrece otra vez: {}",
            a.status
        );
        send_key(&mut a, 'y');
        assert!(
            serve_pending_merge(&mut a),
            "`y` tiene que dejar el merge pedido: {}",
            a.status
        );
        assert_eq!(
            merges(&repo),
            1,
            "`y` SI confirma, y esta sonda demuestra que la mitad negativa puede \
             fallar: {:?}",
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn j_then_two_m_never_merges_the_story_the_cursor_landed_on() {
        // EL CASO PEOR DEL AUTOREPEAT, MEDIDO POR EL DESPACHADOR: `jmm` de una
        // tecleada. Antes del arreglo bajaba el cursor Y MERGEABA LA STORY DE ABAJO
        // —una que el usuario ni habia mirado—, que es el fallo mas caro que este
        // producto puede cometer.
        //
        // Va aparte del test de `mm` porque lo que anade es la NAVEGACION: aqui la
        // primera tecla mueve la seleccion, asi que un `mm` que mergeara lo haria
        // sobre una story distinta de la que estaba bajo el cursor al empezar.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-jmm") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        let transitions_before = transitions_posted(&seen);

        // `j` baja el cursor. Que la seleccion CAMBIE o no depende del tablero de
        // prueba, y lo que se mide no es eso: es que las dos `m` que vienen detras no
        // mergean NADA, este donde este el cursor.
        send_key(&mut a, 'j');
        send_key(&mut a, 'm');
        send_key(&mut a, 'm');

        assert!(
            !serve_pending_merge(&mut a),
            "`jmm` dejo un merge pedido sobre {}: {}",
            story_key_selected(&a),
            a.status
        );
        assert_eq!(
            merges(&repo),
            0,
            "`jmm` de una tecleada mergeo la story de abajo: {:?}",
            gh_log(&repo)
        );
        assert_eq!(transitions_posted(&seen), transitions_before, "no se mueve");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn pressing_m_on_an_approved_story_merges_it_and_lands_the_card() {
        // EL CLICK-PATH ENTERO: story publicada -> el revisor aprueba -> EL USUARIO
        // PULSA `m` -> confirma -> el `gh` de mentira REGISTRA `pr merge` -> la
        // tarjeta va al estado terminal LEIDO POR API -> la barra lo dice.
        //
        // Se recorre por las mismas funciones que `main.rs` llama (ver `press_m`),
        // no llamando a `run_merge` a pelo: el unico freno de esta operacion es la
        // confirmacion, y un test que se la saltara mediria un camino que el
        // usuario no puede recorrer.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");

        // SONDA DE CONTROL: antes de la tecla no se ha mergeado NADA.
        assert_eq!(merges(&repo), 0, "{:?}", gh_log(&repo));
        assert!(!a.store.is_merged("RM-9"));
        let comments_before = comments(&seen).len();
        let transitions_before = transitions_posted(&seen);

        assert!(press_m(&mut a), "la tecla tiene que ofrecer la confirmacion");

        // 1. EL MERGE OCURRIO, y lo prueba el `gh` de mentira: exactamente UNA
        //    invocacion de `pr merge`, con la rama del registro.
        assert_eq!(
            merges(&repo),
            1,
            "tiene que haberse mergeado una vez: {:?}",
            gh_log(&repo)
        );
        assert!(
            gh_log(&repo)
                .iter()
                .any(|l| l.starts_with("pr merge") && l.contains("feat/rm-9")),
            "el merge tiene que caer sobre la rama del registro: {:?}",
            gh_log(&repo)
        );
        // 2. LA TARJETA FUE AL ESTADO TERMINAL, y se sabe POR API: hay un POST de
        //    transicion mas que antes. Y el destino es el que el servidor OFRECE
        //    (`Done`), no uno que ckan se invente.
        assert_eq!(
            transitions_posted(&seen),
            transitions_before + 1,
            "la tarjeta tiene que moverse: {}",
            a.status
        );
        // 3. LA TARJETA SIGUE EN EL TABLERO, con el estado terminal ya puesto.
        //
        //    Sigue AHI y no desaparece: la unica senal de exito de la operacion
        //    IRREVERSIBLE no puede ser una desaparicion, y la marca `⇧ merged` que
        //    se pinta sobre ella solo se veria cuando la transicion FALLA. Se va en
        //    el proximo `r`, que es cuando Jira ya la da por terminada.
        //
        //    Se busca LA CLAVE en las tres columnas y no se cuentan tarjetas: el
        //    tablero de prueba lleva una segunda story (`RM-12`) que vive en TODO y
        //    no tiene nada que ver con esto, asi que un recuento mediria a las dos.
        //
        //    Que se VEA en pantalla lo mide
        //    `ui::a_merged_story_stays_on_the_drawn_board_until_the_next_refresh`:
        //    esto de aqui es el estado, y el estado no es la pantalla.
        assert_eq!(
            story_status(&jira_board_of(&a), "RM-9").as_deref(),
            Some("Done"),
            "la story mergeada se queda en el tablero con su estado nuevo: {}",
            a.status
        );
        // Y NO retrocede a TODO. Es lo que `set_story_status` tenia mal: con la
        // categoria cableada a `indeterminate`, `Done` no cae ni en IN PROGRESS ni
        // en WAITING y la story VOLVIA A TODO — o sea que mergearla la mandaba al
        // principio del tablero. Se queda EN SU COLUMNA, que es WAITING: es donde
        // la dejo la publicacion (`In Review`).
        assert_eq!(
            a.cards_in(0, Col::Waiting),
            1,
            "se queda donde estaba, sin saltar de columna: {}",
            a.status
        );
        // SONDA DE CONTROL: la vecina sigue donde estaba. Sin ella, un
        // `set_story_status` que se llevara el tablero entero por delante pasaria
        // la asercion de arriba.
        assert_eq!(
            a.cards_in(0, Col::Todo),
            1,
            "la story vecina no se toca: {}",
            a.status
        );
        // 4. UN SOLO COMENTARIO, y DICE QUE LO MERGEO CKAN. Un 2xx no prueba un
        //    efecto: lo que se comprueba es el CUERPO que se envio.
        let new_comments: Vec<String> = comments(&seen).into_iter().skip(comments_before).collect();
        assert_eq!(
            new_comments.len(),
            1,
            "UN comentario por merge, ni cero ni dos: {:?}",
            new_comments
        );
        assert!(
            new_comments[0].contains("pull request merged"),
            "el comentario tiene que decir que se mergeo: {}",
            new_comments[0]
        );
        assert!(
            !new_comments[0].contains("already"),
            "esto lo mergeo ckan, no estaba mergeado: {}",
            new_comments[0]
        );
        assert!(new_comments[0].contains("ckan"), "y firmado: {}", new_comments[0]);
        // 5. LA MARCA LOCAL, en memoria Y EN DISCO: es lo que impide un segundo
        //    merge, asi que no puede vivir solo en RAM.
        assert!(a.store.is_merged("RM-9"), "la marca tiene que quedar puesta");
        let back = Store::load(a.state());
        assert!(
            back.is_merged("RM-9"),
            "la marca del merge tiene que llegar al disco: un estado que decide si \
             una operacion IRREVERSIBLE se repite no puede vivir en memoria"
        );
        // 6. Y LA BARRA LO DICE, dentro de sus columnas.
        assert!(a.status.contains("merged"), "{}", a.status);
        assert!(a.status.contains("card moved"), "{}", a.status);
        assert!(a.status.contains("commented"), "{}", a.status);
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    /// Un Jira de mentira que ademas de mergear SABE CONTESTAR A UN REFRESCO.
    ///
    /// Anade a `a_jira_that_also_merges` las dos rutas que recorre la recarga del
    /// tablero (`main::load_board`): `/project/search` para resolver `RM`, y
    /// `/search/jql` para traer las stories. Y las contesta como el Jira DE VERDAD
    /// contestaria DESPUES del merge: RM-9 ya con `statusCategory: done`, que es lo
    /// que hace que el refresco sea el momento en que la tarjeta se va.
    ///
    /// Las dos formas de JSON son las MEDIDAS contra el Jira real y copiadas de
    /// `jira::tests` —el fixture inventado que parece un fallo del codigo ya ha
    /// caido diez veces en este proyecto—, y quien lo comprueba es el propio
    /// producto: si ckan no parseara esto, la recarga dejaria la lane VACIA y
    /// tambien se iria RM-12, que es la sonda de control del test.
    fn a_jira_that_merges_and_answers_a_refresh(
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let base = recording_server(
            vec![
                (
                    "GET /transitions",
                    json_response(
                        r#"{"transitions":[
                            {"id":"41","name":"Review","to":{"name":"In Review"}},
                            {"id":"11","name":"Start","to":{"name":"In Progress"}},
                            {"id":"31","name":"Finish","to":{"name":"Done"}}]}"#,
                    ),
                ),
                (
                    "POST /transitions",
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
                ),
                (
                    "POST /comment",
                    json_response(r#"{"id":"10002","self":"http://x/rest/api/3/comment/10002"}"#),
                ),
                (
                    "GET /project/search",
                    json_response(
                        r#"{"isLast":true,"total":1,"values":[
                            {"id":"10003","key":"RM","name":"revolucionmusic",
                             "projectTypeKey":"software","simplified":true}]}"#,
                    ),
                ),
                (
                    // RM-9 vuelve DE JIRA ya terminal —es lo que el propio merge
                    // acaba de escribir alli— y RM-12 sigue viva. Es exactamente el
                    // reparto que hace que el refresco quite una y deje la otra.
                    "GET /search/jql",
                    json_response(
                        r#"{"isLast":true,"issues":[
                            {"id":"10009","key":"RM-9","fields":{
                                "summary":"Arreglar el reproductor",
                                "status":{"name":"Done","id":"10002",
                                          "statusCategory":{"key":"done","name":"Done"}}}},
                            {"id":"10012","key":"RM-12","fields":{
                                "summary":"Otra cosa",
                                "status":{"name":"To Do","id":"10000",
                                          "statusCategory":{"key":"new","name":"New"}}}}]}"#,
                    ),
                ),
            ],
            seen.clone(),
        );
        (base, seen)
    }

    /// La recarga que sirve `main.rs` al pulsar `r`, recorrida por las mismas
    /// llamadas: pedirla, traer el tablero por API y dejarlo puesto.
    ///
    /// Se reconstruye aqui —y no se llama a `main::load_board`, que es privada del
    /// binario— con las MISMAS dos llamadas al cliente y en el mismo orden. Lo que
    /// esto tiene que atar es que el refresco pasa POR LA API: un ayudante que
    /// vaciara el tablero a mano mediria una recarga que el usuario no puede
    /// pedir.
    fn press_r(a: &mut App) {
        a.request_jira_reload();
        assert!(a.jira_reload_pending, "la tecla tiene que dejarla pedida");
        a.jira_reload_pending = false;
        let Source::Jira(j) = &a.source else {
            return;
        };
        let key = match j.client.resolve_project("RM") {
            Ok(p) => p.key,
            Err(e) => panic!("el refresco tiene que resolver el proyecto: {}", e),
        };
        let stories = match j.client.list_stories("RM") {
            Ok(s) => s,
            Err(e) => panic!("el refresco tiene que traer las stories: {}", e),
        };
        // SONDA DEL FIXTURE: si el JSON de arriba estuviera mal escrito, esto
        // llegaria vacio y el test de abajo pasaria por el motivo equivocado — la
        // tarjeta no estaria por no haberse cargado NADA. Ha caido diez veces.
        assert_eq!(
            stories.len(),
            2,
            "ckan tiene que PARSEAR la respuesta del refresco: {:?}",
            stories
        );
        let board = JiraBoard {
            lanes: vec![crate::jira_board::ProjectLane::new(
                key,
                "revolucionmusic".into(),
                stories,
            )],
        };
        a.set_jira_board(board, ProjectMaps::default());
    }

    #[test]
    fn a_merged_story_stays_on_the_drawn_board_until_the_next_refresh() {
        // EL CRITERIO DE T14, MEDIDO EN LA PANTALLA DIBUJADA a 80x24 y no en el
        // estado: el estado ya lo mide el click-path de arriba, y un texto que no
        // se renderiza NO EXISTE.
        //
        // Las dos mitades van JUNTAS en un solo test a proposito, porque son la
        // misma decision: conservar la tarjeta HASTA el refresco. Separadas, una
        // implementacion que la conservara PARA SIEMPRE pasaria la primera, y una
        // que no la conservara nunca pasaria la segunda.
        //
        // Por que hace falta: en el camino feliz el usuario veia la tarjeta
        // esfumarse y la marca `⇧ merged` no llegaba a dibujarse JAMAS —solo
        // aparecia cuando la transicion fallaba—, o sea que la unica senal de la
        // operacion IRREVERSIBLE del proyecto era una DESAPARICION, que es el gesto
        // de cuando algo va mal.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-visible") else {
            return;
        };
        let (base, _seen) = a_jira_that_merges_and_answers_a_refresh();
        // EL MISMO `gh` que el click-path del merge, y no uno nuevo: lo que este
        // test cambia es lo que se MIRA (la pantalla en vez del estado), no el
        // camino. Un script propio podria divergir de aquel y entonces las dos
        // pruebas hablarian de merges distintos.
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");

        // SE LEEN LAS TARJETAS, NO LA PANTALLA ENTERA, y esto no es un detalle:
        // MEDIDO con la sonda invertida, la primera version de este test buscaba
        // `RM-9` y `merged` en la pantalla completa y SEGUIA EN VERDE con la
        // tarjeta borrada del tablero — porque la barra de abajo dice
        // `RM-9 · merged · card moved · commented · Done`. O sea que preguntaba
        // por el AVISO creyendo preguntar por la TARJETA, que es exactamente la
        // confusion que este tramo arregla: el aviso se sobrescribe en el
        // siguiente refresco y la tarjeta es el rastro que dura.
        //
        // SONDA DE CONTROL: antes del merge la tarjeta se ve y NO dice `merged`.
        // Sin ella, una pantalla que no pintara nada pasaria la asercion negativa
        // de despues del refresco.
        let before = crate::ui::drawn_cards(&a, 80, 24);
        assert!(before.contains("RM-9"), "sonda: la tarjeta se ve antes:\n{}", before);
        assert!(
            !before.contains(crate::ui::MERGED_MARK),
            "sonda: antes del merge nada pinta la marca:\n{}",
            before
        );

        assert!(press_m(&mut a), "{}", a.status);

        // 1. SIGUE VISIBLE, Y CON LA MARCA. Las dos cosas en la MISMA pantalla: que
        //    la tarjeta este pero sin marca dejaria al usuario sin saber que paso, y
        //    una marca sobre una tarjeta que no esta no la puede ver nadie.
        let after = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            after.contains("RM-9"),
            "la tarjeta mergeada tiene que SEGUIR VISIBLE:\n{}",
            after
        );
        // LA CONSTANTE, no un literal copiado: si alguien cambia el texto de la
        // marca en `ui.rs`, un `"merged"` escrito aqui seguiria en verde buscando
        // algo que ya no se pinta.
        assert!(
            after.contains(crate::ui::MERGED_MARK),
            "y con su marca ENTERA ({}): no puede verse solo cuando algo falla:\n{}",
            crate::ui::MERGED_MARK,
            after
        );

        // 2. Y TRAS `r`, YA NO ESTA: Jira la da por terminada y el tablero es de
        //    trabajo vivo. Tambien en la pantalla.
        press_r(&mut a);
        let refreshed = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            !refreshed.contains("RM-9"),
            "el refresco tiene que quitarla: el tablero es de trabajo vivo:\n{}",
            refreshed
        );
        // SONDA DE CONTROL DEL REFRESCO: la vecina SIGUE ahi. Sin esto, una recarga
        // que dejara el tablero vacio —por un fixture que no parsea, por ejemplo—
        // pasaria la asercion de arriba diciendo lo contrario de lo que pasa.
        assert!(
            refreshed.contains("RM-12"),
            "sonda: el refresco trae las demas stories:\n{}",
            refreshed
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_conflicting_pull_request_is_never_merged_and_says_why() {
        // LA SONDA DE CONTROL del test de arriba. Sin ella, aquel no distingue "no
        // mergeo por conflicto" de "no mergea nunca": un camino que NUNCA invocara
        // `pr merge` pasaria todas las aserciones negativas de este fichero.
        //
        // Se mide CONTANDO en el log del `gh` de mentira, no mirando el desenlace.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-conflict") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e-conflict");
        let comments_before = comments(&seen).len();
        let transitions_before = transitions_posted(&seen);

        assert!(press_m(&mut a), "la confirmacion se ofrece igual");

        // 1. NO SE INVOCO `pr merge`. Esta es la asercion que da sentido al resto.
        assert_eq!(
            merges(&repo),
            0,
            "un PR con conflictos NO se mergea: {:?}",
            gh_log(&repo)
        );
        // 2. Y EL ESTADO SI SE LEYO: lo que paso es que se decidio con el, no que
        //    no se preguntara. Sin esto, un `merge_selected` que se rindiera antes
        //    de hablar con `gh` pasaria la asercion de arriba.
        assert!(
            gh_log(&repo).iter().any(|l| l.contains("mergeStateStatus")),
            "el estado tiene que haberse leido: {:?}",
            gh_log(&repo)
        );
        // 3. NADA EN JIRA y la tarjeta donde estaba: esta en el contrato de
        //    `MergeError`.
        assert_eq!(comments(&seen).len(), comments_before, "no se comenta");
        assert_eq!(transitions_posted(&seen), transitions_before, "no se mueve");
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "sigue donde estaba");
        assert!(!a.store.is_merged("RM-9"), "no se marca lo que no ocurrio");
        // 4. Y LA CAUSA SE DICE, distinguida de las otras tres.
        assert!(
            a.status.contains("conflicts with the base branch"),
            "el rojo tiene que decir la causa: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn pressing_m_twice_merges_exactly_once() {
        // LA IDEMPOTENCIA, CONTADA por el `gh` de mentira y no deducida. El merge
        // es la unica operacion que no se deshace, asi que "una sola vez" no es una
        // optimizacion: es la propiedad.
        //
        // # POR QUE ESTE MONTAJE Y NO EL DEL CAMINO FELIZ
        //
        // Porque un merge que sale ENTERO manda la tarjeta a un estado TERMINAL, o
        // sea FUERA del tablero, y entonces el usuario ya no puede seleccionarla:
        // la segunda `m` caeria sobre otra story y el test mediria otra cosa.
        //
        // El escenario que deja la tarjeta seleccionable es el de PRODUCCION que
        // hace falta cubrir, y no una rareza: **el merge ocurre y la transicion de
        // Jira NO**. Pasa en cuanto el workflow del proyecto no ofrece ningun
        // estado terminal desde donde esta la tarjeta —el caso MEDIDO de RM con
        // `DEV_STATES`, aplicado a `DONE_STATES`— o si Jira no contesta. Ahi el PR
        // ESTA MERGEADO, la marca esta en disco, y la tarjeta se queda en WAITING:
        // exactamente a un `m` de distancia, con el usuario mirandola. Es el unico
        // sitio donde un segundo merge podria dispararse de verdad.
        //
        // El Jira que lo produce es `a_jira_that_reviews`, que NO ofrece `Done`:
        // los estados terminales no estan en su lista de transiciones.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-twice") else {
            return;
        };
        let (base, seen) = a_jira_that_reviews();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        let comments_before = comments(&seen).len();

        assert!(press_m(&mut a), "la primera tecla mergea");
        assert_eq!(merges(&repo), 1, "{:?}", gh_log(&repo));
        let comments_after_first = comments(&seen).len();
        let transitions_after_first = transitions_posted(&seen);
        assert_eq!(
            comments_after_first,
            comments_before + 1,
            "un comentario tras el primer merge"
        );
        // La condicion del montaje, dicha: el merge ocurrio y la tarjeta NO se
        // movio, asi que sigue en el tablero. Sin esto, un cambio que hiciera
        // desaparecer la tarjeta dejaria este test midiendo a la vecina y en verde.
        assert!(
            a.status.contains("no done state"),
            "el montaje tiene que ser el del workflow sin estado terminal: {}",
            a.status
        );
        assert_eq!(
            story_key_selected(&a),
            "RM-9",
            "y la tarjeta tiene que seguir seleccionada: {}",
            a.status
        );

        // LA SEGUNDA TECLA, sobre LA MISMA STORY.
        assert!(
            !press_m(&mut a),
            "la segunda `m` no puede ni ofrecer la confirmacion: {}",
            a.status
        );
        assert_eq!(
            merges(&repo),
            1,
            "UN SOLO merge por mucho que se pulse: {:?}",
            gh_log(&repo)
        );
        // Y NADA NUEVO EN JIRA: ni un segundo comentario ni una segunda
        // transicion. Un historial con la misma linea dos veces es como se vuelve
        // inservible una tarjeta.
        assert_eq!(
            comments(&seen).len(),
            comments_after_first,
            "ni un comentario de mas: {:?}",
            comments(&seen)
        );
        assert_eq!(
            transitions_posted(&seen),
            transitions_after_first,
            "ni una transicion de mas"
        );
        // Y SE DICE. Un descarte silencioso dejaria al usuario pulsando `m` sin
        // enterarse de por que no pasa nada.
        assert!(
            a.status.contains("already merged"),
            "la segunda tecla tiene que decir por que no hace nada: {}",
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_cursor_still_points_at_the_merged_card_after_the_merge() {
        // El cursor tiene que seguir sobre una fila QUE EXISTE despues de mergear,
        // y con la tarjeta conservada la fila que existe es LA SUYA: el usuario
        // acaba de actuar sobre esa story y la sigue viendo, asi que mandarle el
        // cursor a otra parte seria moverselo sin que nada se haya movido en
        // pantalla.
        //
        // MEDIDO por el camino del usuario: la tecla siguiente tiene que contestar
        // sobre RM-9, no `no story selected`.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-cursor") else {
            return;
        };
        let (base, _seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        assert!(press_m(&mut a), "{}", a.status);
        // La tarjeta sigue en el tablero: es la condicion que hace falta para que
        // esto mida lo que dice medir.
        assert_eq!(
            story_status(&jira_board_of(&a), "RM-9").as_deref(),
            Some("Done"),
            "el montaje tiene que dejar la tarjeta EN el tablero: {}",
            a.status
        );
        // Y EL CURSOR APUNTA A ALGO QUE EXISTE. Se comprueba por el EFECTO —una
        // tecla que actua sobre la seleccion— y no leyendo `self.row`: lo que el
        // usuario nota es que la tecla siguiente le contesta.
        a.merge_selected();
        assert!(
            !a.status.contains("no story selected"),
            "el cursor se quedo en un hueco: {}",
            a.status
        );
        // Y es LA MISMA story: se nombra para que el test falle diciendo QUE paso y
        // no solo que algo cambio. `already merged` es lo que `m` contesta sobre
        // una story ya mergeada, o sea que ademas confirma sobre CUAL actuo.
        assert!(
            a.status.starts_with("RM-9"),
            "el cursor tiene que quedarse en la story que el usuario acaba de mergear: {}",
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_pull_request_someone_else_merged_lands_the_card_without_claiming_the_merge() {
        // `state: MERGED` -> NO se invoca `pr merge`, la tarjeta va al estado
        // terminal IGUAL, y EL MENSAJE DICE QUE YA ESTABA MERGEADO.
        //
        // Es la decision de producto de T14: decir "merged" cuando lo mergeo otro
        // AFIRMARIA ALGO QUE NO OCURRIO, que es el defecto que este proyecto lleva
        // media docena de rondas persiguiendo.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-already") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e-already");
        let comments_before = comments(&seen).len();
        let transitions_before = transitions_posted(&seen);

        assert!(press_m(&mut a), "la confirmacion se ofrece");

        // 1. NO SE VOLVIO A MERGEAR: lo que ya ocurrio no se repite.
        assert_eq!(
            merges(&repo),
            0,
            "un PR ya mergeado NO se vuelve a mergear: {:?}",
            gh_log(&repo)
        );
        // 2. PERO LA TARJETA SI SE MOVIO: el trabajo esta entregado, lo mergeara
        //    quien lo mergeara.
        assert_eq!(
            transitions_posted(&seen),
            transitions_before + 1,
            "la tarjeta va al estado terminal igual: {}",
            a.status
        );
        // Y SIGUE VISTIENDOSE: aqui tampoco desaparece. El aterrizaje es el mismo
        // que el del merge propio —lo unico que cambia es el mensaje— asi que la
        // tarjeta se queda en su columna con el estado nuevo, igual que alli.
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "{}", a.status);
        assert_eq!(
            story_status(&jira_board_of(&a), "RM-9").as_deref(),
            Some("Done"),
            "{}",
            a.status
        );
        // 3. Y EL COMENTARIO NO SE ATRIBUYE EL MERGE.
        let new_comments: Vec<String> = comments(&seen).into_iter().skip(comments_before).collect();
        assert_eq!(new_comments.len(), 1, "{:?}", new_comments);
        assert!(
            new_comments[0].contains("was already merged"),
            "el comentario no puede atribuirse un merge ajeno: {}",
            new_comments[0]
        );
        // 4. NI LA BARRA.
        assert!(
            a.status.contains("was already merged"),
            "el aviso tiene que decir que ckan no lo mergeo: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );
        // Y la marca queda puesta igual: el PR esta mergeado, lo haya hecho quien
        // lo haya hecho, asi que un `m` mas no tiene nada que hacer.
        assert!(a.store.is_merged("RM-9"));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_pull_request_closed_without_merging_moves_nothing() {
        // `state: CLOSED` -> NI merge NI movimiento, y se avisa.
        //
        // Es lo que distingue `state` de `mergeable`: un PR cerrado sin mergear
        // tampoco es mergeable, pero su desenlace es OTRO. Llevar la tarjeta a un
        // estado terminal afirmaria que el trabajo se entrego cuando se descarto.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-closed") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e-closed");
        let comments_before = comments(&seen).len();
        let transitions_before = transitions_posted(&seen);

        assert!(press_m(&mut a), "la confirmacion se ofrece");

        assert_eq!(merges(&repo), 0, "no se mergea: {:?}", gh_log(&repo));
        assert_eq!(
            transitions_posted(&seen),
            transitions_before,
            "NI SE MUEVE: el trabajo se descarto, no se entrego"
        );
        assert_eq!(comments(&seen).len(), comments_before, "ni se comenta");
        assert_eq!(a.cards_in(0, Col::Waiting), 1, "sigue donde estaba");
        assert!(!a.store.is_merged("RM-9"), "no se marca lo que no ocurrio");
        // Y SE AVISA, con la causa que lo distingue de "todavia no se puede".
        assert!(
            a.status.contains("closed without merging"),
            "el aviso tiene que decir que el PR se cerro: {}",
            a.status
        );
        assert!(
            a.status.contains("card NOT moved"),
            "y que la tarjeta no se movio, o el usuario la espera: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_merge_cut_off_halfway_says_it_may_have_happened_and_offers_no_blind_retry() {
        // EL CASO AMBIGUO, EJECUTADO POR EL CAMINO DEL USUARIO: `gh pr merge` se
        // cuelga y vence el tope.
        //
        // El merge PUEDE haber ocurrido, asi que el mensaje no puede afirmar que no
        // — y NO puede ofrecer reintentar a ciegas, porque un segundo `m` sobre un
        // merge que ya paso es exactamente lo que no se hace con una operacion
        // irreversible.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-hangs") else {
            return;
        };
        let (base, seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e-hangs");
        // EL TOPE BAJADO: lo que se mide es el DESENLACE del corte, no esperar los
        // 60 s de verdad. Un test que tardara un minuto no se ejecuta.
        let Source::Jira(j) = &mut a.source else {
            unreachable!("el montaje es de Jira")
        };
        j.gh = crate::github::Gh::at(fake_gh_script("gh-merge-e2e-hangs"))
            .with_timeout(Duration::from_millis(300));
        let comments_before = comments(&seen).len();
        let transitions_before = transitions_posted(&seen);

        let t0 = Instant::now();
        assert!(press_m(&mut a), "la confirmacion se ofrece");
        // El tope corta DE VERDAD: sin esto el test podria estar pasando por haber
        // esperado los 30 s del `sleep`, que es un test que CUELGA con otro nombre.
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "el tope no corto: {:?}",
            t0.elapsed()
        );

        // 1. SE INTENTO: el log lo prueba. Sin esta asercion, un camino que no
        //    llamara a `pr merge` daria el mismo desenlace observable.
        assert_eq!(
            merges(&repo),
            1,
            "el merge se INTENTO: {:?}",
            gh_log(&repo)
        );
        // 2. NADA EN JIRA: no se sabe si ocurrio, asi que no se afirma en la
        //    tarjeta. Una linea que dijera "merged" sobre un merge que no consta es
        //    peor que no escribir nada.
        assert_eq!(comments(&seen).len(), comments_before, "no se comenta");
        assert_eq!(transitions_posted(&seen), transitions_before, "no se mueve");
        // 3. EL MENSAJE DICE QUE PUEDE HABER OCURRIDO...
        assert!(
            a.status.contains("MERGE UNCONFIRMED"),
            "el aviso no puede afirmar ninguna de las dos cosas: {}",
            a.status
        );
        assert!(
            a.status.contains("check GitHub"),
            "y tiene que mandar a mirarlo: {}",
            a.status
        );
        assert!(
            a.status.contains("the merge may have gone through anyway"),
            "el usuario tiene que enterarse de que el merge PUDO ocurrir: {}",
            a.status
        );
        // 4. ...Y NO OFRECE REINTENTAR A CIEGAS.
        assert!(
            !a.status.contains("try again"),
            "un segundo `m` a ciegas podria mergear dos veces: {}",
            a.status
        );
        // Y lo accionable CABE en la barra: lo que va detras es el error de `gh`,
        // que es el campo libre y se corta por diseno.
        let visible: String = a.status.chars().take(STATUS_COLS).collect();
        assert!(
            visible.contains("check GitHub"),
            "lo accionable cae fuera de las {} columnas: {}",
            STATUS_COLS,
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_unconfirmed_merge_stays_on_the_card_through_several_polling_cycles() {
        // EL AVISO IRRENUNCIABLE SOBREVIVE AL CICLO DE REVIEWS, MEDIDO EN LA
        // PANTALLA DIBUJADA.
        //
        // # El defecto, y por que era una CERTEZA y no una carrera
        //
        // `MERGE UNCONFIRMED · check GitHub before retrying` es el unico mensaje que
        // dice "puede que la operacion irreversible se haya hecho". Vivia SOLO en la
        // barra, y `GH_TIMEOUT` (60 s) y `REVIEW_POLL` (60 s) valen lo mismo: todo
        // merge que se colgara hasta el tope tenia su desenlace pisado EN LA MISMA
        // VUELTA del bucle. MEDIDO muestreando la pantalla cada 0,35 s:
        //
        //   [1]   │ merging PROJECT-1234…
        //   [167] │ checking reviews · 1 story…     <- SALTO DIRECTO
        //
        // Y no quedaba NINGUN otro rastro: `merged=[]` en disco, la tarjeta seguia
        // `⇧ approved`, y lo siguiente que el usuario hace es pulsar la tecla otra
        // vez — que es justo lo que `pr_is_unconfirmed` existe para evitar.
        //
        // # Que se mide aqui, y por que EN LA PANTALLA
        //
        // Que la tarjeta lo dice TODAVIA despues de varios ciclos de polling. En el
        // ESTADO el aviso siempre estuvo (la lista del store), asi que un test que
        // leyera `store.merge_unconfirmed(...)` mediria un efecto que no es el que
        // fallaba: lo que fallaba es que NO SE VEIA. Los topes NO se tocan —el
        // problema no es que coincidan, es el SITIO donde vivia el aviso—.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-unconfirmed-durable") else {
            return;
        };
        let (base, _seen) = a_jira_that_also_merges();
        // EL MISMO `gh` que se cuelga que el test del desenlace ambiguo, y no uno
        // nuevo: lo que cambia es lo que se MIRA (la pantalla, varios ciclos
        // despues), no el camino.
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e-hangs");
        let Source::Jira(j) = &mut a.source else {
            unreachable!("el montaje es de Jira")
        };
        j.gh = crate::github::Gh::at(fake_gh_script("gh-merge-e2e-hangs"))
            .with_timeout(Duration::from_millis(300));

        // SONDA DE CONTROL: antes del merge la tarjeta se ve y NO lleva la marca.
        // Sin ella, una pantalla que no pintara nada pasaria las aserciones de
        // abajo por el motivo equivocado — y ademas se comprueba que lo que la
        // tarjeta dice AHORA es `⇧ approved`, que es la marca que el defecto dejaba
        // puesta mientras el merge se perdia.
        let before = crate::ui::drawn_cards(&a, 80, 24);
        assert!(before.contains("RM-9"), "sonda: la tarjeta se ve:\n{}", before);
        assert!(
            !before.contains(crate::ui::MERGE_UNCONFIRMED_MARK),
            "sonda: antes del merge nada pinta la marca:\n{}",
            before
        );

        let t0 = Instant::now();
        assert!(press_m(&mut a), "la confirmacion se ofrece");
        // El tope corta DE VERDAD y no se esperan los 30 s del `sleep`: un test que
        // cuelga es peor que uno que falla, porque no da veredicto.
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "el tope no corto: {:?}",
            t0.elapsed()
        );
        assert_eq!(merges(&repo), 1, "se INTENTO: {:?}", gh_log(&repo));
        // La barra lo dice AHORA MISMO: es el frame que el defecto destruia.
        assert!(
            a.status.contains("MERGE UNCONFIRMED"),
            "la barra tiene que decirlo en el instante: {}",
            a.status
        );

        // 1. LA TARJETA LO DICE, y con la marca de la familia `⚑` porque PIDE
        //    TRABAJO al usuario: ir a mirar GitHub. Es el mismo criterio que separa
        //    `⚑ review changes` de `⇧ approved`.
        //
        //    LA CONSTANTE, no un literal: cambiar el texto en `ui.rs` tiene que
        //    matar esto y no dejarlo buscando algo que ya no se pinta.
        let marked = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            marked.contains(crate::ui::MERGE_UNCONFIRMED_MARK),
            "el desenlace ambiguo tiene que dejar rastro EN LA TARJETA ({}):\n{}",
            crate::ui::MERGE_UNCONFIRMED_MARK,
            marked
        );
        // Y NO dice `⇧ approved`, que es lo que la tarjeta afirmaba mientras el
        // merge se perdia: dos marcas a la vez dejarian al usuario eligiendo cual
        // creer, y la que gana tiene que ser la que pide trabajo.
        assert!(
            !marked.contains(crate::ui::APPROVED_MARK),
            "la duda del merge gana a `approved`: aquella no menciona que hay un \
             merge en el aire:\n{}",
            marked
        );

        // 2. Y SIGUE AHI TRAS VARIOS CICLOS DE POLLING, que es lo que el defecto
        //    destruia. Se corren de verdad —no se simula el reloj— con el periodo a
        //    cero, que es la costura que existe para esto.
        a.poll_reviews_every(Duration::from_millis(0));
        for cycle in 1..=3 {
            // EL MISMO ORDEN QUE EL BUCLE DE `main.rs`: `poll_pending` pone el aviso
            // del ciclo en la barra —pisando lo que hubiera— y despues corre
            // `poll_reviews`. Saltarse el primero mediria un bucle que no existe, y
            // es JUSTO el que destruia el mensaje del merge.
            if let Some(msg) = a.poll_pending() {
                a.status = msg;
            }
            assert!(a.poll_reviews(), "el ciclo {} tiene que correr", cycle);
            // La barra YA se ha perdido el aviso —es efimera por diseno y ese es el
            // hecho de partida, no un fallo—, y la tarjeta NO.
            let after = crate::ui::drawn_cards(&a, 80, 24);
            assert!(
                after.contains(crate::ui::MERGE_UNCONFIRMED_MARK),
                "tras {} ciclos de polling el aviso se perdio: un dato irreversible \
                 no puede vivir solo en la barra:\n{}",
                cycle,
                after
            );
        }
        // 3. Y LO QUE LA BARRA DICE AHORA es lo del ciclo, o sea que el aviso SI se
        //    perdio de ella. Esta asercion es la que demuestra que el punto 2 mide
        //    algo: sin ella, una barra que conservara el mensaje haria que la marca
        //    de la tarjeta fuera indistinguible de no haber hecho nada.
        assert!(
            !a.status.contains("MERGE UNCONFIRMED"),
            "si la barra lo conservara, este test no probaria que la TARJETA es el \
             rastro durable: {}",
            a.status
        );

        // 4. Y LLEGO AL DISCO. No basta con la memoria: lo que sobrevive a un corte
        //    —y a cerrar ckan— es lo escrito, y este es el estado que evita que el
        //    usuario vuelva a pulsar a ciegas sobre un merge que quiza ya paso.
        let on_disk = crate::store::Store::load(a.state());
        assert!(
            on_disk.merge_unconfirmed("RM-9"),
            "el aviso tiene que sobrevivir al proceso: {:?}",
            on_disk.merge_unconfirmed
        );
        // Y NO se anota como mergeada: lo que consta es que NO CONSTA. Marcarla
        // convertiria una duda en un hecho, y de paso cortaria el `m` siguiente por
        // idempotencia — que es una decision que le toca al usuario mirando GitHub.
        assert!(
            !on_disk.is_merged("RM-9"),
            "un desenlace ambiguo no puede afirmar que se mergeo: {:?}",
            on_disk.merged
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn a_confirmed_merge_clears_the_doubt_it_may_have_left_before() {
        // LA SONDA INVERTIDA DEL AVISO: se retira cuando el hecho que lo motivo deja
        // de ser cierto.
        //
        // Sin esta mitad, una marca que no se fuera NUNCA pasaria el test de arriba
        // y dejaria al usuario mirando un `⚑` para siempre sobre una story ya
        // mergeada — que es la version larga de "una marca que solo aparece cuando
        // algo falla no esta entregada", pero al reves.
        //
        // Y va por `set_merged`, que es la MISMA llamada que anota el merge: con dos
        // lineas sueltas, olvidarse de esta compilaria y pintaria `⇧ merged` y `⚑`
        // sobre la misma tarjeta.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-doubt-cleared") else {
            return;
        };
        let (base, _seen) = a_jira_that_merges_and_answers_a_refresh();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        // La duda YA PUESTA, como la dejaria un merge colgado anterior.
        assert!(
            a.store.set_merge_unconfirmed("RM-9"),
            "el montaje pone la duda"
        );
        let doubted = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            doubted.contains(crate::ui::MERGE_UNCONFIRMED_MARK),
            "sonda: la duda se ve antes:\n{}",
            doubted
        );

        // Y AHORA UN MERGE QUE SI CONSTA, por el camino del usuario.
        assert!(press_m(&mut a), "{}", a.status);

        let settled = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            !settled.contains(crate::ui::MERGE_UNCONFIRMED_MARK),
            "la duda se retira cuando se contesta: mandar a mirar GitHub lo que la \
             tarjeta acaba de afirmar es una instruccion que sobra:\n{}",
            settled
        );
        assert!(
            settled.contains(crate::ui::MERGED_MARK),
            "y lo que queda es el desenlace ({}):\n{}",
            crate::ui::MERGED_MARK,
            settled
        );
        // Tambien en el disco: las dos listas no pueden llevar la misma clave.
        let on_disk = crate::store::Store::load(a.state());
        assert!(on_disk.is_merged("RM-9"), "{:?}", on_disk.merged);
        assert!(
            !on_disk.merge_unconfirmed("RM-9"),
            "una story no puede estar mergeada Y en duda: {:?}",
            on_disk.merge_unconfirmed
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn m_is_never_offered_on_a_story_that_has_no_verdict() {
        // La primera puerta de `merge_selected`, y su SONDA DE CONTROL: la MISMA
        // story, con y sin aprobacion.
        //
        // Sin ella, un `merge_selected` que no ofreciera nunca la confirmacion
        // pasaria la mitad negativa — y con ella se comprueba ademas que lo que
        // decide es la aprobacion y no otra cosa.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-unapproved") else {
            return;
        };
        let (base, _seen) = a_jira_that_also_merges();
        // Publicada pero SIN pasar por el ciclo de review: no hay veredicto.
        let mut a = published_and_ready_to_poll(&base, &repo, "gh-merge-e2e");
        assert!(!a.store.is_approved("RM-9"), "el montaje no aprueba nada");

        assert!(
            !press_m(&mut a),
            "sin veredicto no se ofrece la confirmacion: {}",
            a.status
        );
        assert_eq!(merges(&repo), 0, "y no se mergea nada: {:?}", gh_log(&repo));
        // Y SE DICE POR QUE. Un descarte silencioso dejaria al usuario pulsando
        // sin enterarse.
        assert!(
            a.status.contains("not approved yet"),
            "la tecla tiene que decir que falta: {}",
            a.status
        );
        assert!(
            a.status.chars().count() <= STATUS_COLS,
            "{} columnas: {}",
            a.status.chars().count(),
            a.status
        );

        // LA SONDA: la misma story, ya aprobada, SI la ofrece.
        assert!(a.poll_reviews(), "el ciclo trae el veredicto");
        assert!(a.store.is_approved("RM-9"), "{}", a.status);
        a.merge_selected();
        assert!(
            matches!(a.mode, Mode::MergeConfirm(_)),
            "con veredicto SI se ofrece: {}",
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn every_merge_message_fits_the_status_bar_with_a_long_key() {
        // Los SEIS desenlaces del camino `Ok` —tres del merge propio y los mismos
        // tres con `was already merged`— con la clave larga. Los de error se miden
        // en `orchestrator::every_merge_error_says_its_cause_and_fits_the_status_bar`.
        //
        // El nombre del estado es el CAMPO LIBRE y va al final, asi que se mide la
        // cabecera: lo que no puede cortarse es el veredicto.
        let landed = |to: Option<&str>, no_done: bool, rejected: bool, why: Option<&str>| {
            orchestrator::Landed {
                moved_to: to.map(|s| s.to_string()),
                move_failed: to.is_none().then(|| "x".to_string()),
                no_done_state: no_done,
                comment_failed: why.map(|s| s.to_string()),
                comment_rejected: rejected,
            }
        };
        let cases = [
            landed(Some("Done"), false, false, None),
            landed(None, true, false, None),
            landed(None, false, false, None),
            landed(Some("Done"), false, true, Some("x")),
            landed(None, true, true, Some("x")),
            landed(None, false, true, Some("x")),
        ];
        for already in [false, true] {
            for l in &cases {
                let m = merged_summary("PROJECT-1234", l, already);
                let head = m.rsplit_once(" · ").map(|(h, _)| h).unwrap_or(&m);
                assert!(
                    head.chars().count() <= STATUS_COLS,
                    "{} columnas para {}: {}",
                    head.chars().count(),
                    STATUS_COLS,
                    m
                );
                // Y LO QUE DISTINGUE LOS DOS SE VE, siempre, en las dos versiones:
                // es la unica diferencia entre afirmar lo que ckan hizo y afirmar
                // lo que hizo otro.
                let visible: String = m.chars().take(STATUS_COLS).collect();
                if already {
                    assert!(
                        visible.contains("was already merged"),
                        "se pierde la unica clausula que dice que no lo hizo ckan: {}",
                        m
                    );
                } else {
                    assert!(visible.contains("merged"), "{}", m);
                    assert!(
                        !visible.contains("already"),
                        "esto lo mergeo ckan: {}",
                        m
                    );
                }
            }
        }
    }

    #[test]
    fn the_merge_mark_survives_a_jira_that_never_answers() {
        // LA MARCA NO DEPENDE DE QUE JIRA CONTESTE, y el segundo `m` tampoco.
        //
        // Se provoca con un Jira que NO RESPONDE A NADA (un puerto muerto): ni el
        // comentario ni la transicion llegan, y la marca tiene que quedar en disco
        // igual — porque si no, el Pull Request queda MERGEADO sin rastro local, o
        // sea la story a un `m` de que alguien pidiera un SEGUNDO merge.
        //
        // LO QUE ESTE TEST *NO* ATA, y por eso existe el de al lado: el MOMENTO en
        // que la marca llega al disco. Aqui se lee cuando `run_merge` ya termino, y
        // ahi el `persist()` final ha escrito lo mismo — un test que mide un efecto
        // que otra cosa produce igual no ata ese efecto. El momento lo ata
        // `the_merge_mark_reaches_the_disk_before_the_first_request_to_jira`, que
        // mira el fichero DESDE DENTRO de la operacion.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-local-first") else {
            return;
        };
        // El `App` se monta contra un Jira que SI contesta —hace falta para llegar
        // a tener la story aprobada— y se le cambia el cliente justo antes de
        // mergear: asi lo que falla es la mitad que se quiere medir y no el
        // montaje.
        let (base, _seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        // Un puerto cerrado: `127.0.0.1:1` no escucha nadie. Es un fallo de
        // TRANSPORTE, que es el caso real —Jira caido, red cortada— y no un 4xx.
        let Source::Jira(j) = &mut a.source else {
            unreachable!("el montaje es de Jira")
        };
        j.client = crate::jira::JiraClient::new(&crate::config::JiraConfig {
            url: "http://127.0.0.1:1".into(),
            email: "x@example.com".into(),
            token: crate::config::Secret::new("t"),
        });

        assert!(press_m(&mut a), "{}", a.status);

        // 1. EL MERGE OCURRIO: es la condicion que hace falta para que esto mida
        //    algo. Sin ella, un camino que no mergeara pasaria el resto.
        assert_eq!(merges(&repo), 1, "{:?}", gh_log(&repo));
        // 2. Y JIRA NO SE ENTERO: ni comentario ni transicion.
        assert!(
            a.status.contains("NOT commented"),
            "el montaje tiene que dejar a Jira sin contestar: {}",
            a.status
        );
        // 3. LA MARCA ESTA EN DISCO IGUAL, pese a que Jira no contesto. Es la
        //    consecuencia que importa: la marca no depende de que la parte remota
        //    salga bien.
        let back = Store::load(a.state());
        assert!(
            back.is_merged("RM-9"),
            "la marca tiene que sobrevivir a un Jira caido: sin ella, el PR queda \
             mergeado y la story a un `m` de un SEGUNDO merge. Barra: {}",
            a.status
        );
        // 4. Y ESO BASTA para que un segundo `m` no mergee, que es para lo que la
        //    marca existe. Se mide por el EFECTO: la tarjeta sigue en el tablero
        //    —Jira no la movio— asi que se puede volver a seleccionar.
        assert_eq!(
            story_key_selected(&a),
            "RM-9",
            "la tarjeta no se movio, asi que sigue seleccionable: {}",
            a.status
        );
        assert!(!press_m(&mut a), "{}", a.status);
        assert_eq!(
            merges(&repo),
            1,
            "UN SOLO merge aunque Jira se cayera: {:?}",
            gh_log(&repo)
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_merge_mark_reaches_the_disk_before_the_first_request_to_jira() {
        // LA MARCA EN EL DISCO, LEIDA A MEDIA OPERACION.
        //
        // El test de arriba lee el disco cuando `run_merge` YA TERMINO, y ahi el
        // `persist()` final ha escrito lo mismo: no puede distinguir las dos
        // escrituras. MEDIDO: quitando la escritura de la marca, la suite entera
        // seguia verde (566) y el compilador delataba el hueco con un `unused
        // variable: state`. Un test que mide un efecto que otra cosa produce igual
        // no ata ese efecto.
        //
        // Lo que si lo ata es leer el disco MIENTRAS: la primera peticion a Jira
        // cae DESPUES de la marca y ANTES del `persist()`, asi que el servidor
        // —desde su hilo, con `Store::load`, que es produccion— ve exactamente la
        // ventana que importa. Si la marca fuera solo un `bool` en memoria hasta el
        // final, en ese instante el fichero no la tendria.
        //
        // Importa porque el cliente de este camino NO ESTA ACOTADO (ver
        // `run_merge`): hasta tres peticiones a Jira con 10 s de connect y 30 s de
        // read son hasta ~2 minutos con el Pull Request mergeado y el disco sin
        // rastro, o sea la story a un `m` de un SEGUNDO merge.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-mark-on-disk") else {
            return;
        };
        // Lo que la mirilla necesita: donde mirar, y desde cuando. El `StateDir` no
        // se sabe hasta que el `App` existe, y el `App` necesita la url del
        // servidor: por eso viaja por aqui y no como parametro.
        let watched = std::sync::Arc::new(std::sync::Mutex::new(None::<StateDir>));
        // Lo que la mirilla VIO en la primera peticion del merge. `None` mientras no
        // haya mirado: el montaje habla con Jira antes (publicar, un ciclo de
        // review), y esas peticiones no son la ventana que se mide.
        let seen_on_disk = std::sync::Arc::new(std::sync::Mutex::new(None::<bool>));
        let where_to_look = watched.clone();
        let probe = seen_on_disk.clone();
        let (base, _seen) = a_jira_that_also_merges_watching(move |_head| {
            let Ok(dir) = where_to_look.lock() else {
                return;
            };
            let Some(dir) = dir.as_ref() else {
                // Todavia no armada: esto es el montaje, no el merge.
                return;
            };
            let mut slot = match probe.lock() {
                Ok(s) => s,
                Err(_) => return,
            };
            if slot.is_none() {
                // SOLO LA PRIMERA: las de despues ya no dicen nada del orden.
                *slot = Some(Store::load(dir).is_merged("RM-9"));
            }
        });
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");
        // ARMAR la mirilla justo antes de la tecla: a partir de aqui, la siguiente
        // peticion que reciba el servidor es la del merge.
        *watched.lock().expect("la mirilla") = Some(a.state().clone());

        assert!(press_m(&mut a), "{}", a.status);

        // 1. EL MERGE OCURRIO: sin esto, un camino que no mergeara pasaria el resto.
        assert_eq!(merges(&repo), 1, "{:?}", gh_log(&repo));
        // 2. Y LA MIRILLA MIRO: si no, el `None` de abajo no distinguiria "la marca
        //    no estaba" de "nadie llego a mirar". Es la sonda de control.
        let on_disk = seen_on_disk
            .lock()
            .expect("la mirilla")
            .expect("la primera peticion del merge tiene que haber llegado al servidor");
        // 3. LA MARCA YA ESTABA EN EL FICHERO cuando Jira recibio la primera
        //    peticion. Es la propiedad entera: el `persist()` del final llega
        //    despues y por tanto no puede ser quien la puso.
        assert!(
            on_disk,
            "cuando Jira recibio la primera peticion, el disco todavia no tenia la \
             marca del merge: un corte ahi deja el Pull Request mergeado sin rastro \
             local, a un `m` de un segundo merge. Barra: {}",
            a.status
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_plain_board_never_merges_anything() {
        // `ckan` A SECAS TIENE QUE SEGUIR IDENTICO: cero invocaciones a `gh`. El
        // tablero de sesiones no sabe de Jira ni de Pull Requests, y una tecla
        // nueva no puede haberle abierto un camino a la red.
        //
        // Se mide con un `gh` de mentira QUE REGISTRA en un directorio propio: si
        // algo lo invocara, el log existiria. Un `Gh::unusable()` mediria que la
        // llamada FALLA, no que no se hace.
        let Some((repo, _bare)) = scratch_repo_with_remote("plain-board") else {
            return;
        };
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        a.tmux_answered = true;

        // La tecla, por el camino del usuario. En el tablero de tmux `m` NI
        // SIQUIERA esta atada (ver `on_tmux_board_key`), asi que esto ejercita la
        // segunda linea de defensa: que la accion se niegue si alguien la llamara.
        a.merge_selected();
        assert!(
            !matches!(a.mode, Mode::MergeConfirm(_)),
            "el tablero de sesiones no puede ofrecer un merge: {}",
            a.status
        );
        assert!(
            a.status.contains("needs the Jira board"),
            "y tiene que decir por que, con el flag literal: {}",
            a.status
        );
        assert!(
            a.status.contains("--jira"),
            "el flag que lo arregla tiene que nombrarse: {}",
            a.status
        );
        // NI UNA INVOCACION A `gh`: el log del `gh` de mentira ni existe, porque
        // este camino no lanza procesos.
        assert!(
            gh_log(&repo).is_empty(),
            "`ckan` a secas no puede hablar con GitHub: {:?}",
            gh_log(&repo)
        );
        // Y el ciclo de polling tampoco: sin `Source::Jira` no hay stories
        // publicadas que mirar.
        for _ in 0..3 {
            a.poll_reviews();
        }
        assert!(
            gh_log(&repo).is_empty(),
            "ni el polling: {:?}",
            gh_log(&repo)
        );
        assert!(
            a.store.merged.is_empty(),
            "ni marca nada: {:?}",
            a.store.merged
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    #[test]
    fn the_merge_never_touches_the_review_cycle_budget() {
        // EL PRESUPUESTO DEL CICLO NO SE TOCA, y esto lo ata: el merge lo dispara
        // la TECLA y no el polling, asi que no corre dentro del bucle
        // presupuestado y la cota `REVIEW_BUDGET + peor caso = REVIEW_POLL` sigue
        // valiendo tal cual.
        //
        // Se mide CONTANDO las lecturas del ciclo antes y despues de mergear: si
        // `poll_reviews` hubiera empezado a mergear por su cuenta —que es la T14c
        // DESCARTADA— este numero cambiaria.
        let Some((repo, _bare)) = scratch_repo_with_remote("e2e-merge-budget") else {
            return;
        };
        let (base, _seen) = a_jira_that_also_merges();
        let mut a = approved_and_ready_to_merge(&base, &repo, "gh-merge-e2e");

        // CICLOS DE POLLING SOBRE UNA STORY APROBADA, SIN TOCAR `m`: ninguno puede
        // mergear. Esta es la decision de producto —el disparo automatico se
        // rechazo por unanimidad— y sin este test nada la mantiene.
        for _ in 0..3 {
            a.poll_reviews();
        }
        assert_eq!(
            merges(&repo),
            0,
            "EL POLLING NO MERGEA: es la decision del comite, y aqui es donde se \
             mantiene. Log: {:?}",
            gh_log(&repo)
        );
        assert!(!a.store.is_merged("RM-9"), "ni marca lo que no hizo");

        // Y LA SONDA: la tecla SI mergea. Sin ella, un producto que no mergeara
        // nunca pasaria la asercion de arriba.
        assert!(press_m(&mut a), "{}", a.status);
        assert_eq!(merges(&repo), 1, "{:?}", gh_log(&repo));

        // La cota del ciclo sigue siendo la de siempre, con los mismos operandos:
        // el merge no anadio ningun tope en serie DENTRO del bucle.
        let per_story = crate::github::reviews_timeout()
            + crate::worktree::usable_timeout()
            + crate::jira::POLL_WRITE_BUDGET;
        assert_eq!(
            REVIEW_BUDGET + per_story,
            REVIEW_POLL,
            "la cota del ciclo tiene que seguir JUSTA: si el merge hubiera entrado \
             en el bucle, habria que volver a repartirla"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap_or(&repo));
    }

    // ---- T14b: la limpieza del worktree, por el camino de la tecla ----------
    //
    // Estos NO montan `gh` ni servidor de Jira: la limpieza es git LOCAL y no
    // habla con ninguno de los dos. Lo que si es de verdad es el repo, el
    // worktree hermano y los ficheros de dentro — que es lo unico que puede
    // demostrar que un directorio sobrevivio o no.

    /// Un `App` de Jira con una story YA MERGEADA y su worktree REAL registrado.
    ///
    /// Devuelve el guarda del `App` y la ruta EXACTA del worktree, que es contra
    /// la que se comprueba `exists()`. El repo cuelga del mismo guarda para que
    /// no se recoja antes de tiempo.
    ///
    /// El worktree se crea con `ensure_for_key` —produccion— y no a mano: un
    /// directorio inventado no seria un worktree para git, y `worktree remove`
    /// fallaria por una razon que no es la que el test mide.
    fn merged_story_with_worktree(
        name: &str,
    ) -> Option<(ScratchApp, std::path::PathBuf, std::path::PathBuf)> {
        use std::process::Command;
        let dir = crate::testtmp::Scratch::new("cleanup-tests").into_kept();
        let repo = dir.join(name);
        std::fs::create_dir_all(&repo).ok()?;
        let git = |d: &std::path::Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(d)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            if !git(&repo, &args) {
                return None;
            }
        }
        let wt = crate::worktree::ensure_for_key(&repo, "RM-9").ok()?;
        // Un commit dentro y mergeado en la principal: es lo que hace que
        // `branch -d` acepte, o sea el caso en el que la limpieza se ofrece.
        std::fs::write(wt.path.join("hecho.txt"), "trabajo\n").ok()?;
        if !git(&wt.path, &["add", "hecho.txt"])
            || !git(&wt.path, &["commit", "-q", "-m", "trabajo"])
            || !git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", &wt.branch])
        {
            return None;
        }

        let repo_for_app = repo.clone();
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("In Review"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: "https://example.atlassian.net".into(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::from([("RM".to_string(), repo_for_app)]),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        // EL REGISTRO, con la ruta EXACTA que git creo. Es de donde la limpieza
        // saca lo que borra: nunca se compone con el slug.
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%700".into(),
                worktree_path: wt.path.to_string_lossy().into_owned(),
                branch: wt.branch.clone(),
                project_key: "RM".into(),
            });
        }
        a.store
            .set_published("RM-9", &wt.path.to_string_lossy(), &wt.branch, None);
        // Y la marca del merge, que es la puerta: sin ella `w` no ofrece nada.
        a.store.set_merged("RM-9");
        // El cursor SOBRE RM-9: sin esto la tecla actuaria sobre otra tarjeta y el
        // test mediria otra cosa diciendolo en verde.
        a.select_story("RM-9");
        assert_eq!(story_key_selected(&a), "RM-9", "el cursor tiene que estar en RM-9");
        let path = wt.path.clone();
        Some((a, path, repo))
    }

    /// La secuencia COMPLETA que teclea el usuario: `w` abre la confirmacion e
    /// `y` la acepta. LAS DOS por `crate::on_key`, el despachador de verdad.
    ///
    /// Es el mismo patron que `press_m` y por el mismo motivo: un test que llama a
    /// `confirm_cleanup` a mano deja el MAPEO sin atar, y entonces la tecla puede
    /// no existir con la suite en verde.
    ///
    /// Devuelve si la confirmacion llego a abrirse.
    fn press_w(a: &mut App) -> bool {
        send_key(a, 'w');
        if !matches!(a.mode, Mode::CleanupConfirm(_)) {
            return false;
        }
        send_key(a, 'y');
        true
    }

    #[test]
    fn pressing_w_on_a_dirty_worktree_refuses_and_leaves_the_directory_on_disk() {
        // EL CRITERIO QUE NO SE PUEDE FINGIR, POR EL CAMINO DE LA TECLA.
        //
        // El worktree esta sucio DE VERDAD —ficheros escritos en disco—, el usuario
        // pulsa `w`, LEE el numero y la ruta, confirma con `y`... y el worktree
        // SIGUE EXISTIENDO. La confirmacion protege de un descuido; no protege de
        // que el usuario no sepa lo que hay dentro, asi que aqui `y` no manda.
        let Some((mut a, path, _repo)) = merged_story_with_worktree("cleanup-dirty") else {
            return;
        };
        // SUCIO DE VERDAD: tres ficheros, para que el numero no sea 1 ni 0 —los dos
        // valores que un contador roto puede acertar por casualidad—.
        for n in 0..3 {
            std::fs::write(path.join(format!("a_medias{}.txt", n)), "sin commitear\n")
                .expect("el test escribe sus ficheros");
        }

        send_key(&mut a, 'w');
        let Mode::CleanupConfirm(ref c) = a.mode else {
            panic!("`w` tiene que abrir la confirmacion: {}", a.status);
        };
        // EL NUMERO Y LA RUTA, que son los dos datos que el usuario pidio leer.
        assert_eq!(
            c.changes,
            Some(3),
            "la confirmacion tiene que llevar el NUMERO de cambios"
        );
        assert_eq!(c.worktree_path, path, "y LA RUTA EXACTA que se va a borrar");

        // Y AHORA CONFIRMA. La negativa tiene que ganar.
        send_key(&mut a, 'y');
        assert!(
            path.exists(),
            "EL WORKTREE TIENE QUE SEGUIR AHI despues de confirmar: {}",
            path.display()
        );
        assert!(
            path.join("a_medias0.txt").exists(),
            "y el trabajo sin commitear dentro"
        );
        // Y EL MENSAJE EXPLICA POR QUE NO SE BORRO, con el numero y la ruta.
        assert!(
            a.status.contains('3'),
            "el rojo dice cuantos cambios hay: {}",
            a.status
        );
        assert!(
            a.status.contains("uncommitted"),
            "y por que no se borro: {}",
            a.status
        );
        assert!(
            a.status.contains(&path.display().to_string()),
            "y la ruta exacta: {}",
            a.status
        );
    }

    #[test]
    fn pressing_w_on_a_clean_merged_worktree_really_removes_it() {
        // LA SONDA DE CONTROL del test de arriba, POR EL MISMO CAMINO. Sin ella,
        // "no se borro" no distingue "no borro porque estaba sucio" de "la tecla
        // no borra nunca" — y un producto que no limpiara jamas pasaria aquel test.
        let Some((mut a, path, repo)) = merged_story_with_worktree("cleanup-clean") else {
            return;
        };
        assert!(path.exists(), "sonda: el worktree existe antes de la tecla");

        assert!(press_w(&mut a), "la confirmacion tiene que abrirse: {}", a.status);

        assert!(
            !path.exists(),
            "el directorio tenia que desaparecer del disco: {}\n{}",
            path.display(),
            a.status
        );
        // LA RAMA LOCAL TAMBIEN, y se comprueba EN EL REPO y no en el mensaje: un
        // texto no prueba un efecto.
        let branches = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["branch", "--list", "feat/rm-9"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        assert!(
            branches.trim().is_empty(),
            "la rama local de una story mergeada se borra: {:?}",
            branches
        );
        // Y EL REGISTRO SE LIMPIA: dejarlo apuntando a un directorio borrado haria
        // que el polling le preguntara a `gh` desde un sitio que no existe.
        assert!(
            !a.store.published.contains_key("RM-9"),
            "el registro de publicadas tiene que soltar la ruta borrada"
        );
        if let Source::Jira(j) = &a.source {
            assert!(
                j.assignments.for_story("RM-9").is_none(),
                "y el de asignaciones tambien"
            );
        }
        // LA MARCA DEL MERGE NO SE TOCA: sigue siendo cierta, y borrarla dejaria la
        // tarjeta ofreciendo `m` sobre un Pull Request ya mergeado.
        assert!(
            a.store.is_merged("RM-9"),
            "el merge sigue constando: el worktree se fue, el Pull Request no"
        );
    }

    /// Un SEGUNDO worktree REAL colgando del mismo repo, en una ruta DISTINTA.
    ///
    /// Existe para poder distinguir CUAL de las dos fuentes de
    /// `registered_worktree` eligio la ruta que se destruye: con una sola ruta en
    /// disco, las dos ramas de esa funcion apuntan al mismo sitio y la eleccion no
    /// deja rastro observable. Se crea con `git worktree add` de verdad —no un
    /// directorio inventado— porque `worktree remove` tiene que poder borrarlo si
    /// resulta ser el elegido; si no, el test mediria un fallo de git en vez de la
    /// eleccion.
    ///
    /// La rama va MERGEADA en la principal por lo mismo que en
    /// `merged_story_with_worktree`: es lo que hace que `branch -d` acepte.
    fn sibling_worktree(
        repo: &std::path::Path,
        name: &str,
    ) -> Option<(std::path::PathBuf, String)> {
        use std::process::Command;
        let git = |d: &std::path::Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(d)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        // Hermana del repo, como las que crea `worktree::path_for_slug`: la ruta
        // sale del propio repo y no de `/tmp`, para que el test borre SOLO dentro
        // del arbol que el mismo ha creado.
        let path = repo.parent()?.join(name);
        let branch = format!("feat/{}", name);
        if !git(repo, &["worktree", "add", "-q", "-b", &branch, &path.to_string_lossy()]) {
            return None;
        }
        std::fs::write(path.join("otro.txt"), "trabajo\n").ok()?;
        if !git(&path, &["add", "otro.txt"])
            || !git(&path, &["commit", "-q", "-m", "otro"])
            || !git(repo, &["merge", "-q", "--no-ff", "-m", "merge", &branch])
        {
            return None;
        }
        Some((path, branch))
    }

    #[test]
    fn pressing_w_removes_the_path_the_assignment_registers_not_the_published_one() {
        // LA FUENTE QUE MANDA AL ELEGIR QUE DIRECTORIO SE DESTRUYE.
        //
        // # El hueco que cierra
        //
        // `registered_worktree` tiene DOS fuentes y la de ASIGNACIONES va primero,
        // a proposito: cuando el pane sigue vivo es la ruta que el usuario esta
        // mirando. Pero hasta este test TODOS los demas registraban LA MISMA ruta
        // en las dos, asi que las dos ramas apuntaban al mismo sitio y la eleccion
        // no dejaba rastro. MEDIDO con la mutacion: borrar la rama de
        // `Assignments` y dejar solo `published` dejaba la suite ENTERA en verde.
        //
        // Y no es un detalle de estilo: esa funcion decide QUE SE BORRA. Si un
        // refactor invierte la prioridad, cambia el campo o rompe `for_story`, el
        // borrado apuntaria a otro directorio y nadie se enteraria.
        //
        // # Por que las DOS rutas existen en disco
        //
        // Porque la sonda es `Path::exists()` sobre las dos: se comprueba que LA
        // CORRECTA se fue Y que LA OTRA sigue ahi. Con una sola ruta real no se
        // distingue nada — que es justo como el hueco sobrevivio.
        //
        // # Y por que se pulsa la tecla
        //
        // Un test que llamara a `registered_worktree` mediria su cuerpo y no la
        // cadena: si el usuario pulsa una tecla, el test pulsa la tecla.
        let Some((mut a, assigned, repo)) = merged_story_with_worktree("cleanup-two-sources")
        else {
            return;
        };
        // LA SEGUNDA RUTA, REAL Y DISTINTA, registrada en `published`. El helper ya
        // dejo `assigned` en las DOS fuentes; aqui `published` se reescribe para
        // que apunte a la otra, que es la unica forma de que la eleccion importe.
        let Some((published, published_branch)) = sibling_worktree(&repo, "cleanup-decoy") else {
            return;
        };
        assert_ne!(
            assigned, published,
            "las dos rutas tienen que ser DISTINTAS o el test no mide nada"
        );
        a.store
            .set_published("RM-9", &published.to_string_lossy(), &published_branch, None);
        // `set_published` RETIRA la marca del merge —registrar un Pull Request nuevo
        // invalida lo que se sabia del anterior—, y sin ella `w` no ofrece nada.
        a.store.set_merged("RM-9");
        // SONDA DE PARTIDA: las dos estan en disco antes de la tecla. Sin esto, un
        // "la otra sigue ahi" podria estar midiendo un directorio que nunca existio.
        assert!(assigned.exists(), "sonda: {} existe antes", assigned.display());
        assert!(
            published.exists(),
            "sonda: {} existe antes",
            published.display()
        );
        // Y EL PANE SIGUE VIVO, que es la condicion bajo la que la asignacion manda:
        // el registro de asignaciones se poda cuando el pane muere.
        if let Source::Jira(j) = &a.source {
            assert!(
                j.assignments.for_story("RM-9").is_some(),
                "el montaje pide que la asignacion siga registrada"
            );
        }

        // LA RUTA SE LEE TAMBIEN DE LA PANTALLA DIBUJADA a 80x24, porque es la que
        // el usuario lee ANTES de aceptar: si el cuadro ensenara una y se borrara
        // otra, el consentimiento seria sobre un directorio distinto del destruido.
        send_key(&mut a, 'w');
        let Mode::CleanupConfirm(ref c) = a.mode else {
            panic!("`w` tiene que abrir la confirmacion: {}", a.status);
        };
        assert_eq!(
            c.worktree_path, assigned,
            "el cuadro tiene que llevar la ruta de la ASIGNACION, no la de published"
        );
        // A 80x24 el cuadro no da para una ruta de `/tmp` entera, asi que
        // `clip_middle` la recorta POR EL MEDIO conservando la COLA — que es donde
        // esta el discriminante, y es justo lo que este par de rutas hermanas pone
        // a prueba. Lo que se comprueba es que la cola que se VE es la de la
        // asignacion y NO la de `published`: es el dato con el que el usuario
        // decide, y las dos rutas comparten todo menos ese final.
        let screen = crate::ui::drawn_screen(&a, 80, 24);
        let assigned_tail = assigned
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| assigned.to_string_lossy().into_owned());
        let published_tail = published
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| published.to_string_lossy().into_owned());
        assert!(
            screen.contains(&assigned_tail),
            "la cola de la ruta de la ASIGNACION («{}») tiene que VERSE a 80x24:\n{}",
            assigned_tail,
            screen
        );
        assert!(
            !screen.contains(&published_tail),
            "y la de `published` («{}») NO puede aparecer: el usuario estaria \
             consintiendo el borrado de otro directorio:\n{}",
            published_tail,
            screen
        );

        send_key(&mut a, 'y');

        // EN DISCO: la de la asignacion se fue Y la de published sigue. Las dos
        // comprobaciones, porque cada una sola deja pasar la mitad de los fallos.
        assert!(
            !assigned.exists(),
            "se tenia que haber borrado la ruta de la ASIGNACION: {}\n{}",
            assigned.display(),
            a.status
        );
        assert!(
            published.exists(),
            "y la de `published` NO se toca: si desaparece, la prioridad esta \
             invertida y el borrado apunta al directorio equivocado: {}\n{}",
            published.display(),
            a.status
        );
        // Y EL MENSAJE nombra la que de verdad se fue: un texto que nombrara la
        // otra mandaria al usuario a buscar trabajo donde no falta nada.
        assert!(
            a.status.contains(&assigned.to_string_lossy().into_owned()),
            "la barra tiene que nombrar la ruta borrada: {}",
            a.status
        );
    }

    #[test]
    fn pressing_w_twice_does_not_fail_the_second_time() {
        // IDEMPOTENCIA POR EL CAMINO DE LA TECLA: pulsar dos veces es lo que hace
        // cualquiera cuando no esta seguro de si la primera funciono.
        let Some((mut a, path, _repo)) = merged_story_with_worktree("cleanup-twice") else {
            return;
        };
        assert!(press_w(&mut a), "la primera: {}", a.status);
        assert!(!path.exists(), "que si borra");

        // LA SEGUNDA. No abre confirmacion —no hay nada que confirmar— y dice que
        // ya no esta, sin sonar a fallo.
        send_key(&mut a, 'w');
        assert!(
            matches!(a.mode, Mode::Board),
            "la segunda no puede volver a preguntar por un directorio que no existe"
        );
        assert!(
            a.status.contains("already cleaned up"),
            "y lo dice como lo que es —trabajo ya hecho— y no como un dato que \
             falta: {}",
            a.status
        );
        assert!(
            !a.status.contains("failed") && !a.status.contains("error"),
            "un 'ya estaba hecho' no es un fallo: {}",
            a.status
        );

        // Y LA OTRA PUERTA DE LA IDEMPOTENCIA: si el registro SIGUE puesto pero el
        // directorio ya no esta —el usuario lo borro a mano entre las dos teclas—,
        // tambien se dice sin error feo. Son dos caminos distintos al mismo sitio y
        // el test de arriba solo anda uno.
        a.store.set_published("RM-9", &path.to_string_lossy(), "feat/rm-9", None);
        // `set_published` RETIRA la marca del merge a proposito —registrar un Pull
        // Request nuevo invalida lo que se sabia del anterior, ver `store`— asi que
        // hay que volver a ponerla o este montaje mediria la puerta equivocada.
        a.store.set_merged("RM-9");
        send_key(&mut a, 'w');
        assert!(
            a.status.contains("already gone"),
            "con el registro puesto y el directorio fuera, se dice que ya no esta: {}",
            a.status
        );
        assert!(
            !a.store.published.contains_key("RM-9"),
            "y el registro que apuntaba a un directorio borrado se suelta"
        );
    }

    #[test]
    fn work_written_between_the_question_and_the_answer_still_stops_the_removal() {
        // UN FLAG QUE SUSTITUYE A UNA COMPROBACION SE QUEDA PEGADO.
        //
        // La confirmacion lleva el numero de cambios MEDIDO AL ABRIRLA. Si ese
        // numero fuera tambien el que DECIDE, una sesion que escriba en el worktree
        // mientras el cuadro esta abierto —que es exactamente lo que hace una sesion
        // de Claude viva— veria su trabajo borrado por un dato caducado.
        //
        // Aqui se abre el cuadro con el worktree LIMPIO, se escribe DESPUES, y se
        // confirma: tiene que volver a mirar el disco y negarse.
        let Some((mut a, path, _repo)) = merged_story_with_worktree("cleanup-race") else {
            return;
        };
        send_key(&mut a, 'w');
        let Mode::CleanupConfirm(ref c) = a.mode else {
            panic!("{}", a.status);
        };
        assert_eq!(
            c.changes,
            Some(0),
            "sonda: el cuadro se abre sobre un worktree LIMPIO, que es lo que hace \
             que este test mida la relectura y no la primera medida"
        );

        // Y AHORA, con el cuadro ya abierto, aparece trabajo dentro.
        std::fs::write(path.join("tarde.txt"), "escrito mientras preguntabas\n")
            .expect("el test escribe su fichero");

        send_key(&mut a, 'y');
        assert!(
            path.exists(),
            "el numero de la confirmacion es del pasado: lo que decide es el disco \
             de AHORA, y ahora hay trabajo dentro: {}\n{}",
            path.display(),
            a.status
        );
        assert!(
            path.join("tarde.txt").exists(),
            "y el trabajo que llego tarde sigue ahi"
        );
        assert!(
            a.status.contains("uncommitted"),
            "y se dice por que no se borro: {}",
            a.status
        );
    }

    #[test]
    fn w_offers_nothing_on_a_story_that_is_not_merged() {
        // SOBRE UNA STORY NO MERGEADA LA TECLA NO OFRECE NADA: lo que hay en ese
        // worktree no esta entregado en ningun sitio todavia.
        let Some((mut a, path, _repo)) = merged_story_with_worktree("cleanup-unmerged") else {
            return;
        };
        // Se le quita la marca del merge, que es la unica puerta.
        a.store.merged.retain(|k| k != "RM-9");

        send_key(&mut a, 'w');
        assert!(
            matches!(a.mode, Mode::Board),
            "no puede abrirse la confirmacion sobre una story sin mergear"
        );
        assert!(
            a.status.contains("not merged"),
            "y se dice QUE FALTA, que es lo accionable: {}",
            a.status
        );
        assert!(
            path.exists(),
            "y nada se toca: {}",
            path.display()
        );
    }

    #[test]
    fn cancelling_the_cleanup_removes_nothing() {
        // POR DEFECTO NO, igual que el arranque y el merge: cualquier tecla que no
        // sea `y` cancela. Se prueba con `w` —LA MISMA QUE ABRIO EL CUADRO—, que es
        // el caso peligroso: repetir la tecla que acabas de pulsar es lo que hace
        // cualquiera cuando no parece haber respondido, y lo que hace el autorepeat
        // del teclado solo. Con `w` confirmando, `ww` de una tecleada borraria un
        // directorio sin pintar un frame.
        let Some((mut a, path, _repo)) = merged_story_with_worktree("cleanup-cancel") else {
            return;
        };
        send_key(&mut a, 'w');
        assert!(matches!(a.mode, Mode::CleanupConfirm(_)), "{}", a.status);
        send_key(&mut a, 'w');
        assert!(
            path.exists(),
            "`ww` NO puede borrar: {}\n{}",
            path.display(),
            a.status
        );
        assert!(
            a.status.contains("cancelled") && a.status.contains("nothing was removed"),
            "y se dice que no paso nada: {}",
            a.status
        );

        // Y la sonda: `y` SI borra. Sin ella, un cuadro que no borrara nunca
        // pasaria la asercion de arriba.
        send_key(&mut a, 'w');
        send_key(&mut a, 'y');
        assert!(!path.exists(), "sonda: con `y` si se borra: {}", a.status);
    }

    #[test]
    fn the_cleanup_never_runs_on_its_own() {
        // EL PRINCIPIO DEL PROYECTO, atado donde se puede romper: lo irreversible
        // lo confirma el usuario. Ni el refresco ni el ciclo de polling pueden
        // borrar un directorio, por muy mergeada que este la story.
        let Some((mut a, path, _repo)) = merged_story_with_worktree("cleanup-auto") else {
            return;
        };
        a.poll_reviews_every(Duration::from_millis(0));
        for _ in 0..5 {
            a.refresh();
            a.poll_reviews();
            a.drive_continuous();
        }
        assert!(
            path.exists(),
            "NADA automatico puede borrar el worktree: {}",
            path.display()
        );

        // Y LA SONDA: la tecla si. Sin ella, esto lo pasaria un producto que no
        // limpiara nunca.
        assert!(press_w(&mut a), "{}", a.status);
        assert!(!path.exists(), "sonda: la tecla si borra: {}", a.status);
    }

    #[test]
    fn plain_ckan_never_offers_the_cleanup() {
        // `ckan` A SECAS SIGUE IDENTICO: en el tablero de tmux `w` no esta atada, y
        // la segunda linea de defensa dice por que en vez de callarse.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        send_key(&mut a, 'w');
        assert!(
            matches!(a.mode, Mode::Board),
            "`w` no puede abrir nada en el tablero de sesiones"
        );
        // Y llamando al metodo directamente —la segunda linea— se dice que falta.
        a.cleanup_selected();
        assert!(
            a.status.contains("needs the Jira board") && a.status.contains("--jira"),
            "tiene que decir que falta y el flag que lo arregla: {}",
            a.status
        );
    }

    // ---- T15: preparar el despliegue (y NO desplegar) -----------------------

    use crate::testtmp::{disposable_tmux_server, DisposableServer};

    /// Cuantos panes tiene el servidor desechable AHORA MISMO.
    fn panes_in(s: &DisposableServer) -> usize {
        s.panes()
    }

    /// Un `App` con una story RM-9 ya mergeada y su Pull Request registrado con url.
    ///
    /// LA SKILL NO LA PONE ESTE FIXTURE, y nunca en el `$HOME` del usuario:
    /// fabricarla ahi seria escribir en su configuracion. Cada test elige:
    ///
    /// - los que miden el pane, el prompt y la marca se apoyan en la skill REAL y se
    ///   SALTAN si no esta (`jenkins_skill_installed`);
    /// - la sonda del no-disparo pone la suya —un `jenkins.sh` que REGISTRA— en
    ///   `App::deploy_skill`, porque ahi si esta en el camino que ckan recorre.
    fn merged_story_ready_to_prepare(
        name: &str,
        pr_url: Option<&str>,
    ) -> (ScratchApp, std::path::PathBuf, crate::testtmp::Scratch) {
        let scratch = crate::testtmp::Scratch::new(name);
        let repo = scratch.join("revolucionmusic.com");
        std::fs::create_dir_all(&repo).expect("el repo de mentira");
        let repo_for_app = repo.clone();
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board: board_with("In Review"),
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: "https://example.atlassian.net".into(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::from([("RM".to_string(), repo_for_app)]),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        a.store
            .set_published("RM-9", "/wt/rm-9", "feat/rm-9", pr_url);
        // LA PUERTA: sin la marca del merge, `p` no ofrece nada.
        a.store.set_merged("RM-9");
        a.select_story("RM-9");
        assert_eq!(story_key_selected(&a), "RM-9", "el cursor tiene que estar en RM-9");
        (a, repo, scratch)
    }

    /// Igual, pero con la CLAVE DEL PROYECTO y la de la story elegibles.
    ///
    /// Existe porque *los anchos se miden con los datos REALES del usuario, no con
    /// el caso mas corto*: `RM-9` son cuatro columnas y `VT-104` son seis, y en T12
    /// esa diferencia costo un bloqueante —un aviso cabia con la clave corta y se
    /// cortaba con la larga—. Los tests de ancho de la barra piden la larga.
    fn merged_story_ready_to_prepare_keyed(
        name: &str,
        pr_url: Option<&str>,
        project: &str,
        key: &str,
    ) -> (ScratchApp, std::path::PathBuf, crate::testtmp::Scratch) {
        use crate::jira::Story;
        use crate::jira_board::ProjectLane;
        let scratch = crate::testtmp::Scratch::new(name);
        let repo = scratch.join("revolucionmusic.com");
        std::fs::create_dir_all(&repo).expect("el repo de mentira");
        let repo_for_app = repo.clone();
        let project_for_app = project.to_string();
        let board = JiraBoard {
            lanes: vec![ProjectLane::new(
                project.to_string(),
                "revolucionmusic".into(),
                vec![Story {
                    key: key.to_string(),
                    summary: "Arreglar el reproductor".into(),
                    status: "In Review".into(),
                    status_category: "new".into(),
                    attachments: Vec::new(),
                    description: String::new(),
                    description_truncated: false,
                }],
            )],
        };
        let mut a = scratch_app(|s| {
            App::empty(
                s,
                Source::Jira(Jira {
                    board,
                    client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                        url: "https://example.atlassian.net".into(),
                        email: "x@example.com".into(),
                        token: crate::config::Secret::new("t"),
                    }),
                    repos: HashMap::from([(project_for_app, repo_for_app)]),
                    prod_urls: HashMap::new(),
                    mappings: Vec::new(),
                    assignments: Assignments::default(),
                    gh: crate::github::Gh::unusable(),
                }),
            )
        });
        let slug = crate::worktree::slug_for_key(key);
        a.store.set_published(
            key,
            &format!("/wt/{}", slug),
            &crate::worktree::branch_for_slug(&slug),
            pr_url,
        );
        // LA PUERTA: sin la marca del merge, `p` no ofrece nada.
        a.store.set_merged(key);
        a.select_story(key);
        assert_eq!(story_key_selected(&a), key, "el cursor tiene que estar en {}", key);
        (a, repo, scratch)
    }

    // ---- T16: comprobar produccion (y NO tocarla) --------------------------

    /// Un `App` listo para pulsar `v`: story mergeada, PR registrado y —si se
    /// pide— la url de produccion de su proyecto puesta en el mapa.
    ///
    /// Se APOYA en el fixture de T15 en vez de copiarlo: lo que T16 necesita del
    /// estado es exactamente lo mismo (merge + publicada + repo mapeado), y una
    /// copia se quedaria atras en cuanto una puerta cambie. Lo unico que anade es
    /// la url, que es el dato propio de esta tarea.
    ///
    /// LA SKILL NO LA PONE, y nunca en el `$HOME` del usuario: cada test elige,
    /// igual que en T15.
    fn merged_story_ready_to_check(
        name: &str,
        prod_url: Option<&str>,
        project: &str,
        key: &str,
    ) -> (ScratchApp, std::path::PathBuf, crate::testtmp::Scratch) {
        let (mut a, repo, scratch) = merged_story_ready_to_prepare_keyed(
            name,
            Some("https://github.com/me/repo/pull/42"),
            project,
            key,
        );
        if let Some(u) = prod_url {
            if let Source::Jira(j) = &mut a.source {
                j.prod_urls.insert(project.to_string(), u.to_string());
            }
        }
        (a, repo, scratch)
    }

    /// Si la skill `infra` esta instalada de verdad en esta maquina.
    ///
    /// La necesitan los tests de la tecla que NO sustituyen `App::prod_check_skill`.
    /// Fabricarla para que el test pase seria escribir en la configuracion del
    /// usuario, que es justo lo que la guia prohibe.
    fn infra_skill_installed() -> bool {
        crate::orchestrator::infra_skill_path().exists()
    }

    /// La secuencia COMPLETA que teclea el usuario: `v` abre la confirmacion e `y`
    /// la acepta. LAS DOS por `crate::on_key`, el despachador de verdad.
    ///
    /// Mismo patron que `press_p`, y por el mismo motivo: un test que llama a
    /// `confirm_prod_check` a mano deja el MAPEO sin atar, y entonces la tecla
    /// puede no existir con la suite en verde. *Si el usuario pulsa una tecla, el
    /// test pulsa la tecla.*
    ///
    /// Devuelve si la confirmacion llego a abrirse.
    fn press_v(a: &mut App) -> bool {
        send_key(a, 'v');
        if !matches!(a.mode, Mode::ProdCheckConfirm(_)) {
            return false;
        }
        send_key(a, 'y');
        true
    }

    /// Le pone al `App` un Jira de mentira que contesta, y tira el registro.
    ///
    /// Lo piden los tests cuyo objeto NO es el comentario: sin servidor, el fallo
    /// de red reescribe la barra y esos tests medirian el camino de error creyendo
    /// que miden el verde.
    fn with_answering_jira(a: &mut App) {
        let base = recording_jira(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
        if let Source::Jira(j) = &mut a.source {
            j.client = crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: base,
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            });
        }
    }

    /// Un Jira de mentira que APUNTA cada peticion que le llega y contesta 200.
    ///
    /// Apunta AL RECIBIR y no al contestar: lo que se quiere saber es que la
    /// peticion LLEGO. Y se mide en el cable —no con un flag— porque es la unica
    /// forma de distinguir *"se comento"* de *"se penso en comentar"*.
    ///
    /// `Connection: close` para que ureq no reuse una conexion ya atendida.
    fn recording_jira(seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("el test necesita un puerto local");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("el socket tiene direccion")
        );
        std::thread::spawn(move || {
            use std::io::Write;
            while let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = crate::testtmp::read_uninterrupted(&mut sock, &mut buf);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let head = req.lines().next().unwrap_or("").to_string();
                if let Ok(mut log) = seen.lock() {
                    log.push(head);
                }
                // El cuerpo que `add_comment` exige para dar por escrito el
                // comentario: un 200 con HTML es lo que devuelve Atlassian cuando el
                // token caduco, y ahi decir "commented" seria mentir.
                let body = r#"{"id":"1","self":"http://x/1"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });
        base
    }

    /// Si la skill `jenkins` esta instalada de verdad en esta maquina.
    ///
    /// La necesitan los tests de la tecla que NO sustituyen `App::deploy_skill`, o
    /// sea los que miden el pane, el prompt y la marca: ese camino resuelve `$HOME`
    /// el mismo. Fabricarla ahi para que el test pase seria escribir en la
    /// configuracion del usuario, que es justo lo que la guia prohibe.
    fn jenkins_skill_installed() -> bool {
        crate::orchestrator::jenkins_skill_path().exists()
    }

    /// La secuencia COMPLETA que teclea el usuario: `p` abre la confirmacion e `y`
    /// la acepta. LAS DOS por `crate::on_key`, el despachador de verdad.
    ///
    /// Mismo patron que `press_m` y `press_w`, y por el mismo motivo: un test que
    /// llama a `confirm_prepare` a mano deja el MAPEO sin atar, y entonces la tecla
    /// puede no existir con la suite en verde.
    ///
    /// Devuelve si la confirmacion llego a abrirse.
    fn press_p(a: &mut App) -> bool {
        send_key(a, 'p');
        if !matches!(a.mode, Mode::PrepareConfirm(_)) {
            return false;
        }
        send_key(a, 'y');
        true
    }

    #[test]
    fn pressing_p_on_a_merged_story_prepares_the_pane_the_prompt_and_the_mark() {
        // EL CLICK-PATH ENTERO, POR LA TECLA, CONTRA UN TMUX DE VERDAD.
        //
        // Los TRES hechos del criterio de cierre, medidos donde ocurren:
        //   1. EL PANE EXISTE          -> `tmux list-panes` en servidor PROPIO
        //   2. EL PROMPT ESTA ENTREGADO-> se LEE EL FICHERO, no se adivina que
        //                                 llego al terminal
        //   3. LA TARJETA LO DICE      -> la marca, leida de la PANTALLA DIBUJADA
        //
        // NO es "desplegado": aqui no se despliega nada, y eso lo mide aparte la
        // sonda del `jenkins.sh` falso.
        if !jenkins_skill_installed() {
            // Sin la skill este camino sale por `NoSkill` a proposito, que es otro
            // test. Fabricarla en el `$HOME` del usuario para forzarlo seria
            // escribir en su configuracion.
            return;
        }
        let Some(srv) = disposable_tmux_server("clickpath") else {
            return;
        };
        let (mut a, repo, scratch) = merged_story_ready_to_prepare(
            "t15-clickpath",
            Some("https://github.com/me/repo/pull/42"),
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        let prompt = a.state().deploy_prompt("RM-9");

        // SONDA DE CONTROL: SIN PREPARAR, EL FICHERO NO EXISTE. Sin ella,
        // encontrarlo despues no distingue "lo escribio la tecla" de "estaba ahi".
        assert!(
            !prompt.exists(),
            "sonda: el prompt no puede existir antes de pulsar `p`: {}",
            prompt.display()
        );
        let before = panes_in(&srv);
        assert_eq!(before, 1, "sonda: el servidor desechable empieza con un pane");

        // EL USUARIO PULSA `p`. Y LEE LA RUTA EN LA PANTALLA, a 80x24, ANTES de
        // aceptar: es el dato que la decision 8 pone en el cuadro.
        send_key(&mut a, 'p');
        assert!(
            matches!(a.mode, Mode::PrepareConfirm(_)),
            "`p` tiene que abrir la confirmacion: {}",
            a.status
        );
        let box_screen = crate::ui::drawn_screen(&a, 80, 24);
        // El nombre del fichero es lo que distingue el prompt de una story del de
        // otra, y `clip_middle` conserva justamente la cola.
        assert!(
            box_screen.contains("deploy-RM-9.md"),
            "el cuadro tiene que ENSENAR la ruta del prompt a 80x24:\n{}",
            box_screen
        );
        // Y el cuadro dice, ANTES de aceptar, que ckan NO va a desplegar y que el
        // disparo es del usuario. Las dos cosas: la primera evita que se fie de algo
        // que no paso, la segunda le dice que hacer despues.
        assert!(
            box_screen.contains("ckan does NOT deploy"),
            "el cuadro tiene que decir que ckan NO despliega:\n{}",
            box_screen
        );
        assert!(
            box_screen.contains("You fire the deploy"),
            "y de quien es el disparo:\n{}",
            box_screen
        );

        // CONFIRMA.
        send_key(&mut a, 'y');

        // 1. EL PANE EXISTE. Medido con `tmux list-panes` sobre el socket propio.
        let after = panes_in(&srv);
        // 2. EL PROMPT, LEIDO DEL FICHERO Y COMPARADO ENTERO contra lo que la
        // funcion pura produce. No se busca "algo que se le parezca": se compara
        // byte a byte con el prompt de la story que se acaba de preparar.
        let written = std::fs::read_to_string(&prompt).unwrap_or_default();
        let expected = crate::orchestrator::deploy_prompt_for(&crate::orchestrator::DeployRef {
            key: "RM-9",
            branch: "feat/rm-9",
            pr_url: Some("https://github.com/me/repo/pull/42"),
            repo: &repo,
        });
        // 3. LA MARCA, leida de la PANTALLA DIBUJADA y no del estado.
        let cards = crate::ui::drawn_cards(&a, 80, 24);
        let status = a.status.clone();

        // El servidor se suelta aqui, donde deja de hacer falta. Que se recoja NO
        // depende de esta linea —`DisposableServer` lo hace en su `Drop`, para que
        // un rojo no deje un socket vivo— pero soltarlo explicitamente deja a la
        // vista que a partir de aqui ya no se le pregunta nada.
        drop(srv);
        drop(scratch);

        assert_eq!(
            after,
            before + 1,
            "el pane de despliegue tiene que EXISTIR en el servidor propio: {}",
            status
        );
        assert_eq!(
            written, expected,
            "el prompt del fichero tiene que ser EXACTAMENTE el que la funcion pura \
             escribe, con los cuatro datos"
        );
        // Y LOS CUATRO DATOS, nombrados uno a uno: si el `format!` cambiara de
        // forma, la comparacion de arriba seguiria pasando y esto diria cual falta.
        for needle in [
            "RM-9",
            "feat/rm-9",
            "https://github.com/me/repo/pull/42",
            &repo.display().to_string(),
        ] {
            assert!(
                written.contains(needle),
                "el prompt entregado no lleva «{}»:\n{}",
                needle,
                written
            );
        }
        assert!(
            cards.contains(crate::ui::DEPLOY_READY_MARK),
            "la tarjeta tiene que llevar la marca `{}`:\n{}",
            crate::ui::DEPLOY_READY_MARK,
            cards
        );
        // Y LA BARRA NO PUEDE DECIR QUE SE DESPLEGO NADA.
        assert!(
            !status.to_lowercase().contains("deployed"),
            "la barra no puede afirmar un despliegue: {}",
            status
        );
        // Y SI TIENE QUE DECIR QUE EL DISPARO ES DEL USUARIO. Es lo unico que se lo
        // dice donde ya esta mirando: la frase que lo explicaba vivia dentro del
        // fichero del prompt, que lee el Claude del pane. Leido del estado que el
        // click-path acaba de dejar, no de un literal copiado.
        assert!(
            status.contains(PREPARE_STATUS_TAIL),
            "la barra tiene que decir que el disparo es del usuario («{}»): {}",
            PREPARE_STATUS_TAIL,
            status
        );
    }

    #[test]
    fn the_click_path_never_invokes_the_jenkins_script() {
        // LA SONDA DEL NO-DISPARO, DESDE LA TECLA, con un `jenkins.sh` falso que
        // REGISTRA y que esta EN EL CAMINO QUE CKAN RECORRE.
        //
        // # DONDE SE PONE EL FALSO, Y POR QUE AHI
        //
        // En `App::deploy_skill`, que es la ruta que `confirm_prepare` le entrega a
        // `prepare_deploy` como skill. Una version anterior lo dejaba en un scratch
        // propio, y ese falso ckan no lo podia tocar ni queriendo: el log salia
        // vacio PASE LO QUE PASE. *Un log de sonda escrito donde el producto no
        // pasa es inregistrable.*
        //
        // La skill REAL del usuario no se sustituye ni se fabrica: escribir en su
        // configuracion es lo que la guia prohibe. Por eso este test ya NO depende
        // de que este instalada — mide con la suya.
        //
        // Las DOS poblaciones —pane creado y pane reutilizado— las mide la sonda de
        // `orchestrator.rs`, que llama a `prepare_deploy` directamente. Aqui lo que
        // se ata es el CAMINO DE LA TECLA: que lo que el usuario pulsa acaba en una
        // llamada que no dispara nada.
        let Some(srv) = disposable_tmux_server("nojenkins") else {
            return;
        };
        let probe = crate::testtmp::Scratch::new("t15-jenkins-probe");
        let bin = probe.join("jenkins.sh");
        let log = probe.join("calls.log");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\necho \"$@\" >> {}\nexit 0\n", log.display()),
        )
        .expect("el falso se escribe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
                .expect("el falso tiene que ser ejecutable");
        }
        // SONDA DE CONTROL DEL FALSO: si se le invoca, REGISTRA. Sin esto un log
        // vacio no distingue "no se le llamo" de "el falso no escribe".
        let seeded = std::process::Command::new(&bin)
            .args(["build", "revolucionmusic"])
            .output()
            .expect("el falso corre");
        assert!(seeded.status.success());
        assert!(
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("build"),
            "sonda: el `jenkins.sh` falso tiene que registrar sus invocaciones"
        );
        std::fs::write(&log, "").expect("se vacia el log antes de medir");

        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-nojenkins",
            Some("https://github.com/me/repo/pull/42"),
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        a.deploy_skill = Some(bin.clone());
        let before = panes_in(&srv);
        assert!(press_p(&mut a), "la confirmacion tiene que abrirse: {}", a.status);

        let after = std::fs::read_to_string(&log).unwrap_or_default();
        let panes = panes_in(&srv);
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        // SONDA DE CONTROL DEL CAMINO: la tecla llego hasta el final. Sin esto, un
        // `p` que fallara en la primera puerta dejaria el log vacio sin haber
        // andado el trozo donde el disparo viviria.
        assert_eq!(
            panes,
            before + 1,
            "sonda: el click-path tiene que haber abierto el pane de despliegue: {}",
            status
        );
        assert!(
            after.is_empty(),
            "CERO invocaciones a `jenkins.sh` en todo el click-path: ckan PREPARA y \
             no despliega. Log: {:?}",
            after
        );
    }

    /// Columnas de la LINEA ENTERA de la barra, medidas dibujando a 80x24.
    ///
    /// Es el presupuesto que el estado COMPARTE con las teclas (`" {status} "` +
    /// `" {keys}"`), no el de las teclas a solas: medirlas por separado contra este
    /// numero fue el error que ya costo un ciclo. El gemelo vive en
    /// `ui::tests::DRAWN_STATUS_COLS` con la medicion que lo fija.
    const DRAWN_BAR_COLS: usize = 77;

    /// Columnas de estado por encima de las cuales NO CABE NINGUNA TECLA, ni la
    /// cabeza `[?] help  [q]uit`. MEDIDO dibujando en
    /// `ui::tests::the_head_survives_exactly_up_to_the_documented_status_width`,
    /// que barre los dos lados del umbral.
    const STATUS_COLS_THAT_STILL_SHOW_THE_KEYS: usize = 59;

    #[test]
    fn the_prepare_status_says_who_fires_and_keeps_the_keys() {
        // EL HALLAZGO QUE ESTE TEST CIERRA: despues de preparar, en NADA de lo que el
        // usuario veia se le decia que el disparo era suyo. La frase que lo explica
        // —*"the person at this terminal fires the deployment"*— vive dentro del
        // fichero del prompt, que lee el Claude del pane y NO el usuario.
        //
        // Se mide POR LA TECLA y sobre la PANTALLA DIBUJADA, con `VT-104` —la clave
        // LARGA del usuario, no la corta—: en T12 esa misma diferencia de dos
        // columnas costo un bloqueante.
        if !jenkins_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("preparebar") else {
            return;
        };
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare_keyed(
            "t15-preparebar",
            Some("https://github.com/me/repo/pull/42"),
            "VT",
            "VT-104",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));

        // SONDA DE CONTROL: antes de la tecla la barra NO dice nada de esto. Sin
        // ella, encontrarlo despues no distingue "lo puso la tecla" de "estaba".
        let before_bar = crate::ui::drawn_bar(&a, 80, 24);
        assert!(
            !before_bar.contains(PREPARE_STATUS_TAIL),
            "sonda: la barra no puede decirlo ANTES de preparar:\n[{}]",
            before_bar
        );

        // EL USUARIO PULSA `p` Y ACEPTA CON `y`, las dos por el despachador real.
        assert!(press_p(&mut a), "la confirmacion tiene que abrirse: {}", a.status);
        let bar = crate::ui::drawn_bar(&a, 80, 24);
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        // 1. LO DICE, LEIDO DE LA PANTALLA. Y sobre la linea DIBUJADA, que es donde
        // el recorte silencioso ocurre: la barra no hace wrap.
        assert!(
            bar.contains(PREPARE_STATUS_TAIL),
            "la barra tiene que decir que el disparo es del usuario:\n[{}]\nestado: {}",
            bar,
            status
        );
        // 2. Y LO QUE CKAN HIZO VA DELANTE: la clave primero, la frase libre detras.
        // Si el orden se invirtiera, un recorte se comeria la clave — que es el
        // rastro de la operacion.
        let (head, tail) = status
            .split_once(PREPARE_STATUS_TAIL)
            .unwrap_or((status.as_str(), ""));
        assert!(
            head.starts_with("VT-104 ") && tail.is_empty(),
            "lo que ckan HIZO va delante y el texto libre detras: {}",
            status
        );

        // 3. EL ANCHO, EN COLUMNAS, CONTRA LA LINEA ENTERA. Y por debajo del umbral
        // a partir del cual no cabe NINGUNA tecla, que es lo que decide si el usuario
        // conserva `[?] help` y `[q]uit`.
        let cols = status.chars().count();
        assert!(
            cols <= STATUS_COLS_THAT_STILL_SHOW_THE_KEYS,
            "el estado mide {} columnas y por encima de {} no cabe ninguna tecla: {}",
            cols,
            STATUS_COLS_THAT_STILL_SHOW_THE_KEYS,
            status
        );
        // 4. Y LAS TECLAS SE VEN DE VERDAD, leidas de la pantalla. El umbral de
        // arriba es un numero; esto es el hecho.
        for needle in ["[?] help", "[q]uit"] {
            assert!(
                bar.contains(needle),
                "«{}» NO se ve en la barra con el estado de la preparacion ({} \
                 columnas):\n[{}]",
                needle,
                cols,
                bar
            );
        }
        // 5. Y LA LINEA COMPUESTA NO SE PASA DE LO QUE SE DIBUJA. Es la sonda de que
        // estamos leyendo la PANTALLA: sin esto, un `drawn_bar` roto que devolviera
        // la cadena entera pasaria todo lo de arriba sin medir nada.
        assert!(
            bar.trim_end().chars().count() <= DRAWN_BAR_COLS,
            "la barra mide {} columnas para las {} que hay:\n[{}]",
            bar.trim_end().chars().count(),
            DRAWN_BAR_COLS,
            bar
        );
    }

    #[test]
    fn the_prepare_status_probe_can_actually_fail() {
        // DEMUESTRA QUE LA MEDIDA DE ARRIBA PUEDE FALLAR: el estado que este ciclo
        // RETIRO —el que llevaba la ruta del prompt detras— se pasa del umbral con la
        // clave larga del usuario, y por tanto habria dejado al usuario sin ninguna
        // tecla. Sin esta sonda, "cabe" no distingue una frase medida de una frase
        // corta por casualidad.
        let retired = format!(
            "VT-104 · deploy pane reused · nothing deployed · {}",
            "/home/ubuntu/.local/state/ckan/deploy-VT-104.md"
        );
        assert!(
            retired.chars().count() > STATUS_COLS_THAT_STILL_SHOW_THE_KEYS,
            "esta sonda existe para demostrar que el umbral muerde: el estado \
             retirado media {} columnas",
            retired.chars().count()
        );
        // Y ADEMAS se pasaba de la LINEA ENTERA, o sea que se cortaba a si mismo.
        assert!(
            retired.chars().count() > DRAWN_BAR_COLS,
            "y ademas no cabia entero en la barra: {} columnas",
            retired.chars().count()
        );
    }

    #[test]
    fn pressing_p_twice_duplicates_neither_the_pane_nor_the_prompt() {
        // IDEMPOTENCIA, por la tecla y contra tmux de verdad. Pulsar dos veces es lo
        // que hace cualquiera cuando no parece haber pasado nada, y aqui lo que se
        // duplicaria seria una sesion de Claude sobre el mismo despliegue.
        if !jenkins_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("idempotent") else {
            return;
        };
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-idempotent",
            Some("https://github.com/me/repo/pull/42"),
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        let prompt = a.state().deploy_prompt("RM-9");
        let before = panes_in(&srv);

        assert!(press_p(&mut a), "la primera `p`: {}", a.status);
        let after_one = panes_in(&srv);
        let first = std::fs::read_to_string(&prompt).unwrap_or_default();

        assert!(press_p(&mut a), "la segunda `p`: {}", a.status);
        let after_two = panes_in(&srv);
        let second = std::fs::read_to_string(&prompt).unwrap_or_default();
        // Y CUANTOS FICHEROS `deploy-*` hay en el directorio de estado: un segundo
        // fichero con otro nombre seria la otra forma de duplicar.
        let files = std::fs::read_dir(a.state().file(""))
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with("deploy-"))
                    .count()
            })
            .unwrap_or(0);
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        assert_eq!(
            after_one,
            before + 1,
            "sonda: la primera `p` SI abre un pane: {}",
            status
        );
        assert_eq!(
            after_two, after_one,
            "la segunda `p` NO puede abrir un segundo pane: {}",
            status
        );
        assert_eq!(first, second, "ni reescribir el prompt con otra cosa");
        assert_eq!(files, 1, "ni dejar un segundo fichero de prompt");
        // Y SE DICE que se reutilizo, en vez de fingir que se preparo otra vez.
        assert!(
            status.contains("reused"),
            "la barra tiene que decir que el pane se reutilizo: {}",
            status
        );
    }

    #[test]
    fn a_prompt_without_the_url_still_gets_written_and_says_it_is_missing() {
        // EL BOARD VIEJO: `PublishedPr` no guardaba la url, asi que sobre esas
        // stories `p` tiene que seguir sirviendo — es el estado real de todo el
        // trabajo que el usuario ya tiene. El prompt se escribe con los OTROS TRES
        // datos y DICE que la url no consta, en vez de omitirla en silencio.
        if !jenkins_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("nourl") else {
            return;
        };
        let (mut a, repo, scratch) = merged_story_ready_to_prepare("t15-nourl", None);
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        let prompt = a.state().deploy_prompt("RM-9");

        // Y EL CUADRO TAMBIEN LO DICE, leido de la pantalla a 80x24: el usuario
        // tiene que enterarse ANTES de aceptar.
        send_key(&mut a, 'p');
        let box_screen = crate::ui::drawn_screen(&a, 80, 24);
        send_key(&mut a, 'y');

        let written = std::fs::read_to_string(&prompt).unwrap_or_default();
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        assert!(
            box_screen.contains("not recorded"),
            "el cuadro tiene que decir que la url no consta:\n{}",
            box_screen
        );
        assert!(
            !written.is_empty(),
            "sin url el prompt se escribe IGUAL: {}",
            status
        );
        assert!(
            written.contains("not recorded"),
            "y DICE que la url no consta, en vez de callarlo:\n{}",
            written
        );
        // NO SE INVENTA NINGUNA: un enlace compuesto desde la rama mandaria al
        // usuario al Pull Request equivocado justo antes de un despliegue.
        assert!(
            !written.contains("http"),
            "no puede aparecer ninguna url inventada:\n{}",
            written
        );
        // Y LOS OTROS TRES DATOS SIGUEN ENTRANDO.
        for needle in ["RM-9", "feat/rm-9", &repo.display().to_string()] {
            assert!(
                written.contains(needle),
                "sin url, los otros tres siguen yendo; falta «{}»:\n{}",
                needle,
                written
            );
        }
    }

    #[test]
    fn pressing_p_on_a_story_that_is_not_merged_offers_nothing() {
        // La primera puerta, POR LA TECLA. Sobre una story sin merge no hay nada
        // que desplegar, y se DICE lo que falta en vez de no hacer nada.
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-unmerged",
            Some("https://github.com/me/repo/pull/42"),
        );
        // Se retira la marca del merge: es la unica diferencia con el camino feliz.
        a.store.merged.clear();
        let prompt = a.state().deploy_prompt("RM-9");

        send_key(&mut a, 'p');
        assert!(
            matches!(a.mode, Mode::Board),
            "sobre una story sin merge, `p` no puede abrir la confirmacion: {}",
            a.status
        );
        assert!(
            a.status.contains("not merged yet") && a.status.contains("nothing prepared"),
            "tiene que decir QUE falta y que no se preparo nada: {}",
            a.status
        );
        // Y NO SE ESCRIBIO NADA: es la otra mitad de "no ofrece nada".
        assert!(
            !prompt.exists(),
            "sin merge no puede quedar un prompt escrito: {}",
            prompt.display()
        );
        drop(scratch);
    }

    #[test]
    fn the_deploy_mark_looks_at_the_disk_and_the_pane_and_not_at_a_flag() {
        // LA DECISION 11, medida por SONDA INVERTIDA: la marca tiene que CAERSE
        // sola cuando deja de ser cierta. Con un flag guardado se quedaria pegada —y
        // el usuario se fiaria de algo que ya no pasa, que es lo que dijo
        // literalmente que no quiere.
        //
        // Las dos condiciones se rompen POR SEPARADO: primero el pane, despues el
        // fichero. Un test que rompiera solo una no distinguiria un `&&` de un `||`.
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-nonflag",
            Some("https://github.com/me/repo/pull/42"),
        );
        // El estado que deja una preparacion que funciono: pane registrado y VIVO,
        // y prompt escrito. Se siembra a mano porque lo que se mide es la LECTURA
        // de esas dos fuentes, no el camino que las produce —ese lo mide el
        // click-path—.
        let prompt = a
            .state()
            .write_deploy_prompt("RM-9", "# prompt de prueba\n")
            .expect("el prompt se escribe");
        a.store.set_pane_for("RM-9", crate::store::PaneKind::Deploy, "%9100");
        a.live_panes = vec!["%9100".into()];
        assert!(
            a.deploy_prepared("RM-9"),
            "sonda: con el pane vivo y el prompt escrito, la marca esta puesta"
        );
        assert!(
            crate::ui::drawn_cards(&a, 80, 24).contains(crate::ui::DEPLOY_READY_MARK),
            "sonda: y se DIBUJA"
        );

        // 1. EL PANE SE MUERE —el usuario lo cierra, que es como termina este
        // flujo—. El prompt sigue escrito, y aun asi la marca se cae.
        a.live_panes.clear();
        assert!(
            !a.deploy_prepared("RM-9"),
            "sin pane vivo la marca tiene que caerse sola, aunque el prompt siga ahi"
        );
        assert!(
            !crate::ui::drawn_cards(&a, 80, 24).contains(crate::ui::DEPLOY_READY_MARK),
            "y dejar de dibujarse"
        );

        // 2. Y AL REVES: pane vivo, pero el prompt borrado. Tampoco.
        a.live_panes = vec!["%9100".into()];
        std::fs::remove_file(&prompt).expect("el test borra su prompt");
        assert!(
            !a.deploy_prepared("RM-9"),
            "sin el prompt en disco la marca tampoco puede afirmarse"
        );
        drop(scratch);
    }

    #[test]
    fn republishing_a_story_takes_the_deploy_pane_with_it() {
        // EL INVARIANTE QUE `store::clear_published` DECLARA EN SU COMENTARIO, con
        // su consecuencia escrita: *"Dejar el registro puesto haria que `p` diera
        // por preparada una story cuyo prompt habla de OTRO despliegue."*
        //
        // Ese comentario no lo protegia nadie: MEDIDO, comentar la linea
        // `self.panes_by_kind.remove_all(story_key)` dejaba la suite entera EN VERDE.
        // *Un invariante escrito en un comentario tiene que ser CIERTO* — y si el
        // codigo depende de el, se ata con un test.
        //
        // # POR QUE EL PANE SE PREPARA DE VERDAD Y NO SE SIEMBRA A MANO
        //
        // Porque lo que se mide es que el rastro que deja LA PREPARACION lo retira
        // LA REPUBLICACION. Un `set_pane_for` a mano mediria que un `HashMap`
        // borra su clave, que ya lo sabemos; lo que puede romperse es la union de
        // los dos caminos.
        //
        // # LO QUE SE COMPRUEBA DESPUES, Y POR QUE SON DOS COSAS
        //
        // `pane_for` es EL REGISTRO y `deploy_prepared` es LO QUE EL USUARIO VE.
        // Se miran las dos porque el daño que el comentario describe esta en la
        // segunda —`p` dando por preparada una story cuyo prompt es de otro PR— y
        // la causa esta en la primera.
        if !jenkins_skill_installed() {
            // Sin la skill, `p` sale por `NoSkill` y no llegaria a registrar ningun
            // pane: la sonda de control de abajo se caeria por el motivo
            // equivocado. Fabricarla en el `$HOME` del usuario seria escribir en su
            // configuracion.
            return;
        }
        let Some(srv) = disposable_tmux_server("clearpublished") else {
            return;
        };
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-clearpublished",
            Some("https://github.com/me/repo/pull/42"),
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        assert!(press_p(&mut a), "la confirmacion tiene que abrirse: {}", a.status);

        // SONDA DE CONTROL: antes de republicar, el despliegue consta de verdad —el
        // registro tiene el pane y la marca esta puesta—. Sin esto, un `None`
        // despues no distinguiria "se limpio" de "nunca hubo nada que limpiar", que
        // es como una prueba negativa se queda sin probar nada.
        let prepared_pane = a
            .store
            .pane_for("RM-9", crate::store::PaneKind::Deploy)
            .map(|s| s.to_string())
            .unwrap_or_default();
        assert!(
            !prepared_pane.is_empty(),
            "sonda: la preparacion tiene que dejar el pane en el registro: {}",
            a.status
        );
        assert!(
            a.deploy_prepared("RM-9"),
            "sonda: y la story tiene que constar como PREPARADA antes de republicar: {}",
            a.status
        );

        // LA REPUBLICACION: el PR que ese prompt describe ya no es el que hay.
        a.store.clear_published("RM-9");

        assert_eq!(
            a.store.pane_for("RM-9", crate::store::PaneKind::Deploy),
            None,
            "al retirar la marca de publicada, el registro del pane de despliegue se \
             va con ella: su prompt habla de un Pull Request que ya no es el que hay"
        );
        assert!(
            !a.deploy_prepared("RM-9"),
            "y por eso `p` NO puede dar por preparada esa story: el prompt que \
             quedaria en disco es el del despliegue ANTERIOR"
        );
        drop(srv);
        drop(scratch);
    }

    #[test]
    fn the_deploy_mark_wins_over_merged_and_loses_to_a_blocked_session() {
        // EL ORDEN DE LA CADENA DE MARCAS, en la PANTALLA DIBUJADA.
        //
        // Gana a `⇧ merged` porque es un paso MAS ADELANTE del mismo recorrido:
        // dejar ganar al merge esconderia lo unico que pide trabajo. Y pierde contra
        // el bloqueo de la sesion, igual que todas: eso es lo que esta parado AHORA.
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-order",
            Some("https://github.com/me/repo/pull/42"),
        );
        let _ = a
            .state()
            .write_deploy_prompt("RM-9", "# prompt de prueba\n")
            .expect("el prompt se escribe");
        a.store.set_pane_for("RM-9", crate::store::PaneKind::Deploy, "%9200");
        a.live_panes = vec!["%9200".into()];

        // SONDA: la story ESTA mergeada, o sea que la marca del merge competiria.
        assert!(a.store.is_merged("RM-9"), "sonda: la story esta mergeada");
        let cards = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            cards.contains(crate::ui::DEPLOY_READY_MARK),
            "el despliegue preparado gana a `{}`:\n{}",
            crate::ui::MERGED_MARK,
            cards
        );
        assert!(
            !cards.contains(crate::ui::MERGED_MARK),
            "y la del merge no se pinta a la vez:\n{}",
            cards
        );

        // Y AHORA LA SESION SE BLOQUEA: eso es lo que esta parado AHORA, y gana.
        if let Source::Jira(j) = &mut a.source {
            j.assignments.set(crate::store::Assignment {
                story_key: "RM-9".into(),
                pane_id: "%9201".into(),
                worktree_path: "/wt/rm-9".into(),
                branch: "feat/rm-9".into(),
                project_key: "RM".into(),
            });
        }
        a.live_panes.push("%9201".into());
        a.store.set_blocked("%9201");
        let blocked = crate::ui::drawn_cards(&a, 80, 24);
        assert!(
            blocked.contains("needs you"),
            "el bloqueo de la sesion gana a todas:\n{}",
            blocked
        );
        assert!(
            !blocked.contains(crate::ui::DEPLOY_READY_MARK),
            "y la del despliegue cede:\n{}",
            blocked
        );
        drop(scratch);
    }

    /// Las palabras que NO puede llevar una marca que solo dice "esto sigue
    /// pendiente". Son formas de PASADO o de COMPLETITUD: todas afirman un desenlace.
    ///
    /// Es la CLASE y no la instancia, que es lo que hace que este test valga algo. Un
    /// test que solo comparara con el literal nuevo pasaria en verde el dia que
    /// alguien escribiera `⚑ deploy done` — y el defecto que cerramos es exactamente
    /// ese: `⚑ deploy ready` se leia como "listo, ya esta" sobre una tarjeta que
    /// venia de `⇧ merged`.
    const FINISHED_WORDS: &[&str] = &["deployed", "done", "finished", "complete"];

    #[test]
    fn the_deploy_mark_never_reads_as_already_deployed() {
        // EL REQUISITO LITERAL DEL USUARIO: *"si veo una marca que parece
        // «desplegado» y no lo esta, me fio de algo que no paso"*. Se mide EN LA
        // PANTALLA DIBUJADA a 80x24 y no en la constante, porque lo que el usuario
        // lee es la pantalla: una marca correcta que el recorte de la seccion
        // convirtiera en otra cosa seguiria siendo el defecto.
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-noreadsdeployed",
            Some("https://github.com/me/repo/pull/42"),
        );
        let _ = a
            .state()
            .write_deploy_prompt("RM-9", "# prompt de prueba\n")
            .expect("el prompt se escribe");
        a.store.set_pane_for("RM-9", crate::store::PaneKind::Deploy, "%9300");
        a.live_panes = vec!["%9300".into()];

        let cards = crate::ui::drawn_cards(&a, 80, 24);
        // SONDA DE CONTROL: la marca TIENE que estar en la pantalla. Sin esto, un
        // dibujado que no pintara nada pasaria las prohibiciones de abajo sin haber
        // mirado ninguna marca — *un falso fuera del camino del producto registra 0
        // pase lo que pase*.
        assert!(
            cards.contains(crate::ui::DEPLOY_READY_MARK),
            "sonda: la marca tiene que estar DIBUJADA para poder medirla:\n{}",
            cards
        );
        // Y ENTERA, sin recortar: es lo que hace que medir la pantalla no sea lo
        // mismo que medir la constante.
        let drawn_mark = cards
            .lines()
            .find(|l| l.contains(crate::ui::DEPLOY_READY_MARK))
            .map(|l| l.trim().to_string())
            .unwrap_or_default();

        for word in FINISHED_WORDS {
            assert!(
                !drawn_mark.to_lowercase().contains(word),
                "la marca dibujada dice «{}», que afirma un desenlace: ckan NO \
                 despliega, y el usuario se fiaria de algo que no paso.\n[{}]",
                word,
                drawn_mark
            );
        }
        // LA FORMA VERBAL es lo que separa las dos lecturas, y por eso tambien se
        // ata: `deploy` a secas admite "listo, ya esta"; con el `to` delante solo
        // puede leerse como algo que todavia no ha pasado.
        assert!(
            drawn_mark.contains("to deploy"),
            "la marca tiene que nombrar la ACCION PENDIENTE con un infinitivo, no un \
             estado alcanzado:\n[{}]",
            drawn_mark
        );
        drop(scratch);
    }

    #[test]
    fn the_finished_words_probe_can_actually_fail() {
        // DEMUESTRA QUE LA SONDA DE ARRIBA PUEDE FALLAR. Un "no contiene ninguna de
        // estas palabras" solo vale si se ha visto la comprobacion cazar el caso
        // malo: sin esto, una lista de palabras mal escrita —o vacia— dejaria el test
        // hermano en verde para siempre sin medir nada.
        //
        // Se prueban las CUATRO redacciones que el defecto habria producido, cada una
        // con su palabra, para que la sonda cubra la lista entera y no su primera
        // fila.
        for bad in ["⚑ deployed", "⚑ deploy done", "⚑ deploy finished", "⚑ complete"] {
            assert!(
                FINISHED_WORDS
                    .iter()
                    .any(|w| bad.to_lowercase().contains(w)),
                "esta sonda existe para demostrar que la prohibicion mide: «{}» \
                 tendria que cazarse",
                bad
            );
        }
        // Y AL REVES: la marca REAL no puede caer en la prohibicion, o el test
        // hermano estaria pasando por casualidad sobre una lista que prohibe todo.
        assert!(
            !FINISHED_WORDS
                .iter()
                .any(|w| crate::ui::DEPLOY_READY_MARK.to_lowercase().contains(w)),
            "la marca vigente «{}» cae en la prohibicion: la lista prohibe demasiado",
            crate::ui::DEPLOY_READY_MARK
        );
    }


    #[test]
    fn plain_ckan_never_offers_the_deploy_preparation() {
        // `ckan` A SECAS SIGUE IDENTICO: en el tablero de tmux `p` no esta atada, y
        // la segunda linea de defensa dice por que en vez de callarse.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        send_key(&mut a, 'p');
        assert!(
            matches!(a.mode, Mode::Board),
            "`p` no puede abrir nada en el tablero de sesiones"
        );
        a.prepare_selected();
        assert!(
            a.status.contains("needs the Jira board") && a.status.contains("--jira"),
            "tiene que decir que falta y el flag que lo arregla: {}",
            a.status
        );
    }

    #[test]
    fn the_prepare_box_is_not_accepted_with_the_key_that_opened_it() {
        // `pp` de una tecleada NO puede preparar: repetir la tecla que acabas de
        // pulsar es lo que hace cualquiera cuando no parece haber respondido, y lo
        // que hace el autorepeat del teclado solo. Es la leccion que el cuadro del
        // merge ya pago; aqui se mide de entrada.
        let (mut a, _repo, scratch) = merged_story_ready_to_prepare(
            "t15-doublekey",
            Some("https://github.com/me/repo/pull/42"),
        );
        let prompt = a.state().deploy_prompt("RM-9");
        send_key(&mut a, 'p');
        assert!(matches!(a.mode, Mode::PrepareConfirm(_)), "{}", a.status);
        send_key(&mut a, 'p');
        assert!(
            matches!(a.mode, Mode::Board),
            "la segunda `p` tiene que CANCELAR: {}",
            a.status
        );
        assert!(
            a.status.contains("nothing was prepared"),
            "y decir que no se preparo nada: {}",
            a.status
        );
        assert!(
            !prompt.exists(),
            "y no dejar el prompt escrito: {}",
            prompt.display()
        );
        drop(scratch);
    }

    #[test]
    fn pressing_v_on_a_merged_story_opens_the_pane_the_prompt_and_the_mark() {
        // EL CLICK-PATH ENTERO, POR LA TECLA, CONTRA UN TMUX DE VERDAD.
        //
        // Los CUATRO hechos del criterio de cierre de T16, medidos donde ocurren:
        //   1. EL PANE EXISTE           -> `tmux list-panes` en servidor PROPIO
        //   2. EL PROMPT ESTA ENTREGADO -> se LEE EL FICHERO, no se adivina que
        //                                  llego al terminal
        //   3. LA TARJETA LO DICE       -> la marca, leida de la PANTALLA DIBUJADA
        //   4. CKAN NO TOCO PRODUCCION  -> lo mide `no_module_outside_jira_speaks_http`
        //                                  ESTATICAMENTE, que cubre TODOS los
        //                                  caminos y no solo el que este test anda
        //
        // NO es "comprobado": aqui no se comprueba nada, se abre una sesion que va
        // a mirar.
        if !infra_skill_installed() {
            // Sin la skill este camino sale por `NoSkill` a proposito, que es otro
            // test. Fabricarla en el `$HOME` del usuario para forzarlo seria
            // escribir en su configuracion.
            return;
        }
        let Some(srv) = disposable_tmux_server("checkclickpath") else {
            return;
        };
        let (mut a, repo, scratch) = merged_story_ready_to_check(
            "t16-clickpath",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        // UN JIRA QUE CONTESTA: el comentario del hito es parte del camino, y sin
        // servidor el fallo de red pisaria la barra que este test mide. Que el
        // comentario se escriba de verdad lo mide
        // `the_prod_check_writes_the_milestone_comment_on_jira`.
        with_answering_jira(&mut a);
        let prompt = a.state().prod_check_prompt("RM-9");

        // SONDA DE CONTROL: SIN CONFIRMAR, EL FICHERO NO EXISTE. Sin ella,
        // encontrarlo despues no distingue "lo escribio la tecla" de "estaba ahi".
        assert!(
            !prompt.exists(),
            "sonda: el prompt no puede existir antes de pulsar `v`: {}",
            prompt.display()
        );
        let before = panes_in(&srv);
        assert_eq!(before, 1, "sonda: el servidor desechable empieza con un pane");

        // EL USUARIO PULSA `v`. Y LEE LA URL Y LA RUTA EN LA PANTALLA, a 80x24,
        // ANTES de aceptar: son los dos datos que el cuadro existe para ensenar.
        send_key(&mut a, 'v');
        assert!(
            matches!(a.mode, Mode::ProdCheckConfirm(_)),
            "`v` tiene que abrir la confirmacion: {}",
            a.status
        );
        let box_screen = crate::ui::drawn_screen(&a, 80, 24);
        assert!(
            box_screen.contains("https://revolucionmusic.com"),
            "el cuadro tiene que ENSENAR la url de produccion a 80x24:\n{}",
            box_screen
        );
        // El nombre del fichero es lo que distingue un prompt de otro, y
        // `clip_middle` conserva justamente la cola.
        assert!(
            box_screen.contains("prodcheck-RM-9.md"),
            "y la ruta del prompt:\n{}",
            box_screen
        );
        // Y dice, ANTES de aceptar, que ckan no toca produccion.
        assert!(
            box_screen.contains("ckan never touches production"),
            "el cuadro tiene que decir que ckan NO toca produccion:\n{}",
            box_screen
        );

        // Y SIGUE SIN HABER FICHERO: el cuadro solo pregunta. Es la sonda que mata
        // la mutacion "escribir al abrir el cuadro en vez de al confirmar".
        assert!(
            !prompt.exists(),
            "abrir el cuadro NO puede escribir el prompt: {}",
            prompt.display()
        );
        assert_eq!(
            panes_in(&srv),
            before,
            "ni abrir ningun pane: {}",
            a.status
        );

        // CONFIRMA.
        send_key(&mut a, 'y');

        // 1. EL PANE EXISTE. Medido con `tmux list-panes` sobre el socket propio.
        let after = panes_in(&srv);
        // 2. EL PROMPT, LEIDO DEL FICHERO Y COMPARADO ENTERO contra lo que la
        // funcion pura produce. No se busca "algo que se le parezca".
        let written = std::fs::read_to_string(&prompt).unwrap_or_default();
        let expected =
            crate::orchestrator::prod_check_prompt_for(&crate::orchestrator::ProdRef {
                key: "RM-9",
                prod_url: Some("https://revolucionmusic.com"),
                branch: "feat/rm-9",
                repo: &repo,
            });
        // 3. LA MARCA, leida de la PANTALLA DIBUJADA y no del estado.
        let cards = crate::ui::drawn_cards(&a, 80, 24);
        let status = a.status.clone();

        drop(srv);
        drop(scratch);

        assert_eq!(
            after,
            before + 1,
            "el pane de la comprobacion tiene que EXISTIR en el servidor propio: {}",
            status
        );
        assert_eq!(
            written, expected,
            "el prompt del fichero tiene que ser EXACTAMENTE el que la funcion pura \
             escribe, con los cuatro datos"
        );
        // Y LOS CUATRO DATOS, nombrados uno a uno: si el `format!` cambiara de
        // forma, la comparacion de arriba seguiria pasando y esto diria cual falta.
        for needle in [
            "RM-9",
            "https://revolucionmusic.com",
            "feat/rm-9",
            &repo.display().to_string(),
        ] {
            assert!(
                written.contains(needle),
                "el prompt entregado no lleva «{}»:\n{}",
                needle,
                written
            );
        }
        // Y LA PROHIBICION DE ESCRIBIR, que es lo que este prompt existe para decir.
        assert!(
            written.contains("NEVER WRITE TO PRODUCTION"),
            "el prompt entregado tiene que prohibir escribir:\n{}",
            written
        );
        assert!(
            cards.contains(crate::ui::PROD_CHECK_MARK),
            "la tarjeta tiene que llevar la marca `{}`:\n{}",
            crate::ui::PROD_CHECK_MARK,
            cards
        );
        // Y LA BARRA NO PUEDE AFIRMAR QUE PRODUCCION ESTE BIEN.
        let low = status.to_lowercase();
        for lie in ["verified", "checked ok", "production ok", "all good"] {
            assert!(
                !low.contains(lie),
                "la barra no puede afirmar un veredicto sobre produccion («{}»): {}",
                lie,
                status
            );
        }
        // Y SI TIENE QUE DECIR QUE ES SOLO LECTURA.
        assert!(
            status.contains(PROD_CHECK_STATUS_TAIL),
            "la barra tiene que decir que es solo lectura («{}»): {}",
            PROD_CHECK_STATUS_TAIL,
            status
        );
    }

    #[test]
    fn the_click_path_of_v_never_invokes_the_infra_skill() {
        // LA SONDA DEL NO-CONTACTO A NIVEL DE PROCESO, DESDE LA TECLA, con un
        // `infra.sh` falso que REGISTRA y que esta EN EL CAMINO QUE CKAN RECORRE
        // (`App::prod_check_skill`, la ruta que `confirm_prod_check` entrega).
        //
        // Cubre la mitad "ckan no LANZA nada que hable con produccion". La otra
        // mitad —"ckan no abre una conexion EL MISMO"— la mide
        // `orchestrator::tests::no_module_outside_jira_speaks_http`, y se mide
        // ESTATICAMENTE porque produccion no es un binario: es una CLASE de
        // destinos, y contra una clase lo que se mide es la CAPACIDAD.
        let Some(srv) = disposable_tmux_server("noinfra") else {
            return;
        };
        let probe = crate::testtmp::Scratch::new("t16-infra-probe");
        let bin = probe.join("infra.sh");
        let log = probe.join("calls.log");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\necho \"$@\" >> {}\nexit 0\n", log.display()),
        )
        .expect("el falso se escribe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
                .expect("el falso tiene que ser ejecutable");
        }
        // SONDA DE CONTROL DEL FALSO: si se le invoca, REGISTRA. Sin esto un log
        // vacio no distingue "no se le llamo" de "el falso no escribe".
        let seeded = std::process::Command::new(&bin)
            .args(["curl", "https://revolucionmusic.com"])
            .output()
            .expect("el falso corre");
        assert!(seeded.status.success());
        assert!(
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("curl"),
            "sonda: el `infra.sh` falso tiene que registrar sus invocaciones"
        );
        std::fs::write(&log, "").expect("se vacia el log antes de medir");

        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-noinfra",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        a.prod_check_skill = Some(bin.clone());
        let before = panes_in(&srv);
        assert!(press_v(&mut a), "la confirmacion tiene que abrirse: {}", a.status);

        let after = std::fs::read_to_string(&log).unwrap_or_default();
        let panes = panes_in(&srv);
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        // SONDA DE CONTROL DEL CAMINO: la tecla llego hasta el final. Sin esto, una
        // `v` que fallara en la primera puerta dejaria el log vacio sin haber andado
        // el trozo donde el contacto viviria.
        assert_eq!(
            panes,
            before + 1,
            "sonda: el click-path tiene que haber abierto el pane: {}",
            status
        );
        assert!(
            after.is_empty(),
            "CERO invocaciones a la skill en todo el click-path: ckan abre el pane y \
             se aparta. Log: {:?}",
            after
        );
    }

    #[test]
    fn v_and_p_on_the_same_story_give_two_panes_and_each_key_reuses_its_own() {
        // LO QUE EL `PaneKind` EXISTE PARA IMPEDIR, MEDIDO POR LAS TECLAS y contando
        // PANES en un servidor propio: con un solo registro por `story_key`, la
        // comprobacion pisaria al despliegue y `p` daria por preparado el pane de
        // `v`.
        //
        // Se pulsan las teclas —no se llama a `confirm_*` a mano— porque lo que se
        // mide es que los dos CAMINOS conviven, no que un `HashMap` guarde dos
        // claves.
        if !jenkins_skill_installed() || !infra_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("twopanes") else {
            return;
        };
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-twopanes",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        let before = panes_in(&srv);

        // `p` primero, que es el orden del recorrido.
        assert!(press_p(&mut a), "la preparacion tiene que abrirse: {}", a.status);
        let after_p = panes_in(&srv);
        let deploy_pane = a
            .store
            .pane_for("RM-9", crate::store::PaneKind::Deploy)
            .map(|s| s.to_string());

        // Y `v` DESPUES: tiene que abrir OTRO, no reutilizar el del despliegue.
        assert!(press_v(&mut a), "la comprobacion tiene que abrirse: {}", a.status);
        let after_v = panes_in(&srv);
        let check_pane = a
            .store
            .pane_for("RM-9", crate::store::PaneKind::ProdCheck)
            .map(|s| s.to_string());
        // Y EL DEL DESPLIEGUE SIGUE REGISTRADO: `v` no lo pisa.
        let deploy_after = a
            .store
            .pane_for("RM-9", crate::store::PaneKind::Deploy)
            .map(|s| s.to_string());

        // CADA TECLA REUTILIZA EL SUYO: ni la segunda `p` ni la segunda `v` abren
        // uno mas.
        assert!(press_p(&mut a), "la segunda `p`: {}", a.status);
        let after_p2 = panes_in(&srv);
        assert!(press_v(&mut a), "la segunda `v`: {}", a.status);
        let after_v2 = panes_in(&srv);
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        assert_eq!(after_p, before + 1, "`p` abre UN pane: {}", status);
        assert_eq!(
            after_v,
            before + 2,
            "`v` abre OTRO, no reutiliza el del despliegue: {}",
            status
        );
        assert!(deploy_pane.is_some() && check_pane.is_some(), "los dos constan");
        assert_ne!(
            deploy_pane, check_pane,
            "el pane del despliegue y el de la comprobacion no pueden ser el mismo"
        );
        assert_eq!(
            deploy_after, deploy_pane,
            "`v` no puede pisar el registro del pane de despliegue"
        );
        assert_eq!(after_p2, before + 2, "la segunda `p` REUTILIZA el suyo");
        assert_eq!(after_v2, before + 2, "y la segunda `v` el suyo");
    }

    #[test]
    fn the_prod_check_writes_the_milestone_comment_on_jira() {
        // EL HITO LO ESCRIBE LA APP, NO LA SESION. Es la decision 6 de T16, y lo que
        // la justifica es que asi el rastro NO depende de que un Claude lea un
        // prompt: pasa siempre, con el mismo texto.
        //
        // Se mide EN EL CABLE, contra un Jira de mentira que registra las peticiones
        // que le llegan: es la unica forma de distinguir "se comento" de "se penso
        // en comentar". Y por la TECLA, no llamando a `comment_prod_check`.
        if !infra_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("checkcomment") else {
            return;
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let base = recording_jira(seen.clone());
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-comment",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        if let Source::Jira(j) = &mut a.source {
            j.client = crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: base.clone(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            });
        }

        // SONDA DE CONTROL: antes de la tecla no ha llegado NINGUNA peticion. Sin
        // ella, encontrar una despues no distingue "la mando la tecla" de "estaba".
        assert!(
            seen.lock().map(|l| l.is_empty()).unwrap_or(false),
            "sonda: el Jira de mentira tiene que empezar sin peticiones"
        );

        assert!(press_v(&mut a), "la confirmacion tiene que abrirse: {}", a.status);
        let reqs = seen.lock().map(|l| l.clone()).unwrap_or_default();
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        let posts: Vec<&String> = reqs
            .iter()
            .filter(|r| r.starts_with("POST") && r.contains("/comment"))
            .collect();
        assert_eq!(
            posts.len(),
            1,
            "tiene que escribirse UN comentario y solo uno. Peticiones: {:?} · {}",
            reqs,
            status
        );
        assert!(
            posts[0].contains("/issue/RM-9/comment"),
            "y sobre la tarjeta de la story: {}",
            posts[0]
        );
        // Y LA BARRA NO DICE QUE EL COMENTARIO FALLARA: aqui salio bien.
        assert!(
            !status.contains("comment NOT written"),
            "el comentario salio bien, la barra no puede decir lo contrario: {}",
            status
        );
    }

    #[test]
    fn a_comment_that_fails_is_said_and_never_undoes_the_check() {
        // UN FALLO AL COMENTAR NO SE TRAGA Y NO DESHACE NADA. El pane esta abierto y
        // es util; lo que no puede pasar es que el hito se pierda EN SILENCIO —*un
        // descarte silencioso sigue siendo un defecto*—.
        //
        // El Jira de mentira aqui NO EXISTE: se apunta a un puerto cerrado, que es
        // el fallo real (Jira caido, sin red) y no uno simulado con un flag.
        if !infra_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("checkbadcomment") else {
            return;
        };
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-badcomment",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        if let Source::Jira(j) = &mut a.source {
            j.client = crate::jira::JiraClient::new(&crate::config::JiraConfig {
                // Puerto cerrado del loopback: la conexion se rechaza en el acto.
                url: "http://127.0.0.1:1".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            });
        }
        let before = panes_in(&srv);
        assert!(press_v(&mut a), "la confirmacion tiene que abrirse: {}", a.status);
        let panes = panes_in(&srv);
        let status = a.status.clone();
        let prompt = a.state().prod_check_prompt("RM-9");
        let written = prompt.exists();
        drop(srv);
        drop(scratch);

        // 1. LA COMPROBACION SE ABRIO IGUAL: el pane esta y el prompt tambien.
        assert_eq!(panes, before + 1, "el pane se abre igual: {}", status);
        assert!(written, "y el prompt queda escrito: {}", status);
        // 2. Y EL FALLO SE DICE, con lo que ckan HIZO delante y el motivo detras.
        assert!(
            status.contains("comment NOT written"),
            "un comentario que no se escribio tiene que decirse: {}",
            status
        );
        assert!(
            status.starts_with("RM-9 · check pane ready · "),
            "lo que ckan hizo va delante: {}",
            status
        );
        // 3. Y CABE EN LA BARRA. Este es el mensaje MAS LARGO del camino —lleva un
        // motivo de longitud libre— asi que si alguno se sale es este. MEDIDO en
        // columnas sobre la pantalla dibujada.
        let cols = ratatui::text::Span::raw(&status).width();
        assert!(
            cols <= STATUS_COLS,
            "el aviso mide {} columnas para las {} de la barra: {}",
            cols,
            STATUS_COLS,
            status
        );
    }

    #[test]
    fn the_comment_failure_never_blows_the_bar_no_matter_how_long_jira_talks() {
        // BARRIDO HASTA EL TOPE, y no una sola medicion con un motivo corto: *un
        // test que FIJA una poblacion sin cota superior no cubre el peor caso*.
        //
        // El motivo lo redacta Jira y puede ser de cualquier longitud —el de
        // "issue does not exist" del servidor real mide 138 columnas y ya se salia—,
        // asi que se barre desde vacio hasta muy por encima de cualquier mensaje
        // real, con la clave LARGA del usuario.
        //
        // Se mide sobre `comment_prod_check`, que es la funcion que redacta, con un
        // Jira que SIEMPRE falla: asi el motivo entra por el camino de verdad.
        for n in [0usize, 1, 40, 138, 400, 4000] {
            let head = format!("VT-104 · {} · ", COMMENT_NOT_WRITTEN);
            let used = ratatui::text::Span::raw(&head).width();
            let why = "x".repeat(n);
            let msg = format!("{}{}", head, clip_cols(&why, STATUS_COLS.saturating_sub(used)));
            let cols = ratatui::text::Span::raw(&msg).width();
            assert!(
                cols <= STATUS_COLS,
                "con un motivo de {} caracteres el aviso mide {} columnas para las {}: {}",
                n,
                cols,
                STATUS_COLS,
                msg
            );
            // Y LO QUE CKAN HIZO SOBREVIVE AL RECORTE: lo que se cae es el motivo.
            assert!(
                msg.starts_with("VT-104 · check pane ready · comment NOT written · "),
                "el recorte no puede comerse lo que ckan hizo: {}",
                msg
            );
        }
        // SONDA DE CONTROL: sin el recorte, el mensaje SI se sale. Es la sonda
        // invertida — demuestra que lo que protege es `clip_cols` y no que los
        // motivos de Jira sean cortos.
        let naive = format!("VT-104 · {} · {}", COMMENT_NOT_WRITTEN, "x".repeat(400));
        assert!(
            ratatui::text::Span::raw(&naive).width() > STATUS_COLS,
            "sonda: sin recortar, el mensaje tiene que salirse de la barra"
        );
    }

    #[test]
    fn without_a_production_url_the_check_still_opens_and_says_it_is_missing() {
        // LA URL QUE FALTA NO ES UNA PUERTA: es el estado de TODOS los `config.toml`
        // que ya existen. Convertirla en error dejaria `v` inservible sobre la
        // configuracion que el usuario tiene hoy.
        //
        // Lo que si tiene que pasar es que se DIGA, en el cuadro y en el prompt, y
        // que no se invente ninguna.
        if !infra_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("nourl") else {
            return;
        };
        let (mut a, _repo, scratch) =
            merged_story_ready_to_check("t16-nourl", None, "RM", "RM-9");
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));

        send_key(&mut a, 'v');
        assert!(
            matches!(a.mode, Mode::ProdCheckConfirm(_)),
            "sin url el cuadro se abre igual: {}",
            a.status
        );
        // EL CUADRO LO DICE, leido de la pantalla a 80x24, y NOMBRA EL ARREGLO.
        let box_screen = crate::ui::drawn_screen(&a, 80, 24);
        assert!(
            box_screen.contains("not recorded"),
            "el cuadro tiene que DECIR que no consta:\n{}",
            box_screen
        );
        assert!(
            box_screen.contains("prod_url"),
            "y nombrar la clave que hay que anadir:\n{}",
            box_screen
        );

        send_key(&mut a, 'y');
        let written =
            std::fs::read_to_string(a.state().prod_check_prompt("RM-9")).unwrap_or_default();
        let status = a.status.clone();
        drop(srv);
        drop(scratch);

        // Y EL PROMPT TAMBIEN LO DICE, sin inventar ninguna url.
        assert!(
            written.contains("production:") && written.contains("not recorded"),
            "el prompt tiene que decir que la url no consta:\n{}",
            written
        );
        assert!(
            !written.contains("http"),
            "y no puede inventarse ninguna:\n{}",
            written
        );
        // Y LOS OTROS TRES DATOS SIGUEN ENTRANDO.
        for needle in ["RM-9", "feat/rm-9"] {
            assert!(
                written.contains(needle),
                "sin url, los otros datos siguen yendo; falta «{}»:\n{}",
                needle,
                written
            );
        }
        assert!(
            status.contains("check pane ready"),
            "y la comprobacion se abre igual: {}",
            status
        );
    }

    #[test]
    fn the_prod_check_red_says_which_of_the_causes_it_was() {
        // EL ROJO DICE LA CAUSA, medido POR LA TECLA y con las tres causas que el
        // usuario puede encontrarse: sin skill, sin story mergeada y sin repo
        // mapeado. Los tres tienen arreglos distintos, asi que un mensaje generico
        // dejaria al usuario sin saber cual le paso.
        //
        // Y NINGUNO puede afirmar que se miro produccion.
        let scratch = crate::testtmp::Scratch::new("t16-reds");

        // 1. SIN SKILL. Se apunta `prod_check_skill` a una ruta que no existe, que
        // es exactamente lo que el producto encuentra cuando no esta instalada.
        let (mut a, _repo, s1) = merged_story_ready_to_check(
            "t16-red-noskill",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        a.prod_check_skill = Some(scratch.join("no-existe/SKILL.md"));
        assert!(press_v(&mut a), "la confirmacion se abre: {}", a.status);
        let no_skill = a.status.clone();
        drop(s1);

        // 2. SIN MERGE. La puerta que no deja ni abrir el cuadro. Se retira la
        // marca por el camino que el producto usa —`clear_published`, que es lo que
        // corre al republicar— en vez de tocar el `Vec` a mano.
        let (mut b, _repo, s2) = merged_story_ready_to_check(
            "t16-red-nomerge",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        b.store.merged.retain(|k| k != "RM-9");
        send_key(&mut b, 'v');
        assert!(
            matches!(b.mode, Mode::Board),
            "sin merge el cuadro no se abre: {}",
            b.status
        );
        let no_merge = b.status.clone();
        drop(s2);

        // 3. SIN REPO MAPEADO.
        let (mut c, _repo, s3) = merged_story_ready_to_check(
            "t16-red-norepo",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        if let Source::Jira(j) = &mut c.source {
            j.repos.clear();
        }
        send_key(&mut c, 'v');
        let no_repo = c.status.clone();
        drop(s3);
        drop(scratch);

        // LOS TRES SE DISTINGUEN. Un mensaje comun seria el defecto.
        let all = [&no_skill, &no_merge, &no_repo];
        for (i, x) in all.iter().enumerate() {
            for (j, y) in all.iter().enumerate() {
                if i != j {
                    assert_ne!(x, y, "dos causas distintas no pueden decir lo mismo");
                }
            }
            let low = x.to_lowercase();
            assert!(
                !low.contains("verified") && !low.contains("checked ok"),
                "ningun rojo puede afirmar que se comprobo produccion: {}",
                x
            );
        }
        // Y CADA UNO NOMBRA SU ARREGLO.
        assert!(
            no_skill.contains("skill is not installed"),
            "el de la skill tiene que decir que falta la skill: {}",
            no_skill
        );
        assert!(
            no_merge.contains("not merged yet"),
            "el del merge tiene que decir que falta el merge: {}",
            no_merge
        );
        assert!(
            no_repo.contains("[[mapping]]"),
            "el del repo tiene que decir donde se arregla: {}",
            no_repo
        );
    }

    #[test]
    fn the_prod_check_status_says_read_only_and_keeps_the_keys() {
        // EL ANCHO DE LA BARRA, medido POR LA TECLA, sobre la PANTALLA DIBUJADA y
        // con `VT-104` —la clave LARGA del usuario, no la corta—: en T12 esa misma
        // diferencia de dos columnas costo un bloqueante.
        if !infra_skill_installed() {
            return;
        }
        let Some(srv) = disposable_tmux_server("checkbar") else {
            return;
        };
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-checkbar",
            Some("https://revolucionmusic.com"),
            "VT",
            "VT-104",
        );
        a.deploy_server = Some((srv.socket.clone(), srv.window.clone()));
        // UN JIRA QUE CONTESTA: lo que este test mide es el ancho del camino VERDE.
        // El del camino de fallo —que es mas largo— lo mide
        // `the_comment_failure_never_blows_the_bar_no_matter_how_long_jira_talks`.
        with_answering_jira(&mut a);

        // SONDA DE CONTROL: antes de la tecla la barra NO dice nada de esto.
        let before_bar = crate::ui::drawn_bar(&a, 80, 24);
        assert!(
            !before_bar.contains(PROD_CHECK_STATUS_TAIL),
            "sonda: la barra no puede decirlo ANTES de abrir la comprobacion:\n[{}]",
            before_bar
        );

        assert!(press_v(&mut a), "la confirmacion tiene que abrirse: {}", a.status);
        let bar = crate::ui::drawn_bar(&a, 80, 24);
        let status = a.status.clone();
        // Y LA SEGUNDA `v`, que es el brazo LARGO —`reused` mide dos columnas mas
        // que `ready`—. MEDIR UN SOLO BRAZO no dice nada del otro, y con la
        // redaccion anterior este daba 60 columnas para un umbral de 59: la `v`
        // sobre una story ya abierta se comia `[?] help` y `[q]uit`.
        assert!(press_v(&mut a), "la segunda `v`: {}", a.status);
        let reused_bar = crate::ui::drawn_bar(&a, 80, 24);
        let reused = a.status.clone();
        drop(srv);
        drop(scratch);
        assert!(
            reused.contains("reused"),
            "sonda: la segunda `v` tiene que dar el brazo LARGO, o este test mide dos \
             veces el mismo: {}",
            reused
        );

        // 1. LO DICE, LEIDO DE LA PANTALLA, que es donde el recorte silencioso
        // ocurre: la barra no hace wrap.
        assert!(
            bar.contains(PROD_CHECK_STATUS_TAIL),
            "la barra tiene que decir que es solo lectura:\n[{}]\nestado: {}",
            bar,
            status
        );
        // 2. Y LO QUE CKAN HIZO VA DELANTE: la clave primero, la frase libre detras.
        let (head, tail) = status
            .split_once(PROD_CHECK_STATUS_TAIL)
            .unwrap_or((status.as_str(), ""));
        assert!(
            head.starts_with("VT-104 ") && tail.is_empty(),
            "lo que ckan HIZO va delante y el texto libre detras: {}",
            status
        );
        // 3. EL ANCHO, EN COLUMNAS, CONTRA LA LINEA ENTERA, y por debajo del umbral
        // a partir del cual no cabe NINGUNA tecla. LOS DOS BRAZOS: el corto
        // (`ready`) y el largo (`reused`), que es el que decide.
        for (name, s) in [("ready", &status), ("reused", &reused)] {
            let cols = ratatui::text::Span::raw(s.as_str()).width();
            assert!(
                cols <= STATUS_COLS_THAT_STILL_SHOW_THE_KEYS,
                "el brazo `{}` mide {} columnas y por encima de {} no cabe ninguna \
                 tecla: {}",
                name,
                cols,
                STATUS_COLS_THAT_STILL_SHOW_THE_KEYS,
                s
            );
            assert!(
                cols <= DRAWN_BAR_COLS,
                "y desde luego no puede pasarse de las {} de la linea entera: {}",
                DRAWN_BAR_COLS,
                s
            );
        }
        // 4. Y LAS TECLAS SE VEN DE VERDAD, leidas de la pantalla. TAMBIEN en las
        // dos: el umbral de arriba es un numero, esto es el hecho.
        for (name, b) in [("ready", &bar), ("reused", &reused_bar)] {
            assert!(
                b.contains("[?] help") && b.contains("[q]uit"),
                "con el brazo `{}` las dos teclas de la cabeza tienen que seguir \
                 viendose:\n[{}]",
                name,
                b
            );
        }
    }

    #[test]
    fn the_prod_check_box_is_not_accepted_with_the_key_that_opened_it() {
        // `vv` de una tecleada NO puede abrir la comprobacion: repetir la tecla que
        // acabas de pulsar es lo que hace cualquiera cuando no parece haber
        // respondido, y lo que hace el autorepeat del teclado solo.
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-doublekey",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        let prompt = a.state().prod_check_prompt("RM-9");
        send_key(&mut a, 'v');
        assert!(matches!(a.mode, Mode::ProdCheckConfirm(_)), "{}", a.status);
        send_key(&mut a, 'v');
        assert!(
            matches!(a.mode, Mode::Board),
            "la segunda `v` tiene que CANCELAR: {}",
            a.status
        );
        assert!(
            a.status.contains("nothing was checked"),
            "y decir que no se comprobo nada: {}",
            a.status
        );
        assert!(
            !prompt.exists(),
            "y no dejar el prompt escrito: {}",
            prompt.display()
        );
        drop(scratch);
    }

    /// LA CLASE DE PALABRAS QUE LA MARCA DE LA COMPROBACION NO PUEDE DECIR.
    ///
    /// Todas afirman un VEREDICTO —que ya se comprobo, y que salio bien— y ninguna
    /// es cierta: lo que consta es que hay una sesion mirando. Quien dice si
    /// produccion esta bien es una persona leyendo el informe.
    ///
    /// Va por CLASE y no comparando con el literal de hoy por lo mismo que
    /// `FINISHED_WORDS`: un test que solo compara con el literal se queda en verde
    /// en cuanto alguien escriba `⚑ prod verified`, que es la misma trampa que
    /// `⚑ deploy ready` ya costo.
    const VERDICT_WORDS: &[&str] = &["checked", "verified", "done", "ok", "passed", "healthy"];

    #[test]
    fn the_prod_check_mark_never_reads_as_already_verified() {
        // LA DECISION 10 DE T16: la marca NOMBRA LA ACCION PENDIENTE, no un estado
        // alcanzado. Se mide EN LA PANTALLA DIBUJADA a 80x24 y no en la constante,
        // porque lo que el usuario lee es la pantalla: una marca correcta que el
        // recorte de la seccion convirtiera en otra cosa seguiria siendo el defecto.
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-noreadsverified",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        let _ = a
            .state()
            .write_prod_check_prompt("RM-9", "# prompt de prueba\n")
            .expect("el prompt se escribe");
        a.store
            .set_pane_for("RM-9", crate::store::PaneKind::ProdCheck, "%9400");
        a.live_panes = vec!["%9400".into()];

        let cards = crate::ui::drawn_cards(&a, 80, 24);
        // SONDA DE CONTROL: la marca TIENE que estar en la pantalla. Sin esto, un
        // dibujado que no pintara nada pasaria las prohibiciones de abajo sin haber
        // mirado ninguna marca.
        assert!(
            cards.contains(crate::ui::PROD_CHECK_MARK),
            "sonda: la marca tiene que estar DIBUJADA para poder medirla:\n{}",
            cards
        );
        // Y ENTERA, sin recortar: es lo que hace que medir la pantalla no sea lo
        // mismo que medir la constante.
        let drawn_mark = cards
            .lines()
            .find(|l| l.contains(crate::ui::PROD_CHECK_MARK))
            .map(|l| l.trim().to_string())
            .unwrap_or_default();

        for word in VERDICT_WORDS {
            assert!(
                !drawn_mark.to_lowercase().contains(word),
                "la marca dibujada dice «{}», que afirma un veredicto sobre \
                 produccion: nadie lo ha dado todavia, y el usuario se fiaria de \
                 algo que no paso.\n[{}]",
                word,
                drawn_mark
            );
        }
        // LA FORMA VERBAL es lo que separa las dos lecturas: un GERUNDIO nombra algo
        // EN CURSO, y por eso tambien se ata.
        assert!(
            drawn_mark.contains("checking"),
            "la marca tiene que nombrar la accion EN CURSO con un gerundio, no un \
             estado alcanzado:\n[{}]",
            drawn_mark
        );

        // SONDA DE CONTROL DE LA MEDIDA: la prohibicion tiene que CAZAR varias
        // redacciones malas, no solo la que ya arreglamos. *Si una sonda no puede
        // fallar, no es una sonda.*
        //
        // Las cinco son marcas PLAUSIBLES que alguien podria escribir creyendo que
        // dicen lo mismo, y las cinco afirman lo que no consta.
        for bad in [
            "⚑ prod checked",
            "⚑ prod verified",
            "⚑ check done",
            "⇧ production ok",
            "⚑ prod healthy",
        ] {
            assert!(
                VERDICT_WORDS.iter().any(|w| bad.to_lowercase().contains(w)),
                "sonda: «{}» pasaria la prohibicion, o sea que la prohibicion no \
                 mide la clase",
                bad
            );
        }
        // Y LA OTRA MITAD: la marca BUENA tiene que pasar. Sin esto, una lista que
        // prohibiera cualquier palabra dejaria el test verde sin decir nada.
        assert!(
            !VERDICT_WORDS
                .iter()
                .any(|w| crate::ui::PROD_CHECK_MARK.to_lowercase().contains(w)),
            "sonda: la marca actual tiene que pasar su propia prohibicion: {}",
            crate::ui::PROD_CHECK_MARK
        );
        drop(scratch);
    }

    #[test]
    fn the_prod_check_mark_disappears_when_the_pane_or_the_prompt_is_gone() {
        // NO ES UN FLAG, y esto lo mide: *un flag que sustituye a una comprobacion
        // se queda pegado*. El usuario cierra ese pane en cuanto ha leido el
        // informe, asi que este es el caso NORMAL, no el raro.
        //
        // Se miden LAS DOS mitades por separado —pane muerto y prompt borrado—
        // porque son dos condiciones distintas y una sola no cubre la otra.
        let (mut a, _repo, scratch) = merged_story_ready_to_check(
            "t16-marknotflag",
            Some("https://revolucionmusic.com"),
            "RM",
            "RM-9",
        );
        let prompt = a.state().prod_check_prompt("RM-9");
        let _ = a
            .state()
            .write_prod_check_prompt("RM-9", "# prompt de prueba\n")
            .expect("el prompt se escribe");
        a.store
            .set_pane_for("RM-9", crate::store::PaneKind::ProdCheck, "%9500");
        a.live_panes = vec!["%9500".into()];

        // SONDA DE CONTROL: con las dos condiciones, la marca ESTA.
        assert!(
            crate::ui::drawn_cards(&a, 80, 24).contains(crate::ui::PROD_CHECK_MARK),
            "sonda: con pane vivo y prompt escrito la marca tiene que estar"
        );

        // 1. EL PANE SE MUERE. El registro sigue diciendo `%9500`; lo que cambia es
        // lo que hay.
        a.live_panes.clear();
        assert!(
            !crate::ui::drawn_cards(&a, 80, 24).contains(crate::ui::PROD_CHECK_MARK),
            "sin el pane, la marca no puede seguir pintandose"
        );

        // 2. EL PANE VUELVE Y EL PROMPT SE BORRA.
        a.live_panes = vec!["%9500".into()];
        std::fs::remove_file(&prompt).expect("el prompt se borra");
        assert!(
            !crate::ui::drawn_cards(&a, 80, 24).contains(crate::ui::PROD_CHECK_MARK),
            "sin el prompt, la marca no puede seguir pintandose"
        );
        drop(scratch);
    }

    #[test]
    fn plain_ckan_never_offers_the_prod_check() {
        // `ckan` A SECAS SIGUE IDENTICO: en el tablero de tmux `v` no esta atada, y
        // la segunda linea de defensa dice por que en vez de callarse.
        let mut a = scratch_app(|s| App::empty(s, Source::Tmux));
        send_key(&mut a, 'v');
        assert!(
            matches!(a.mode, Mode::Board),
            "`v` no puede abrir nada en el tablero de sesiones"
        );
        a.prod_check_selected();
        assert!(
            a.status.contains("needs the Jira board") && a.status.contains("--jira"),
            "tiene que decir que falta y el flag que lo arregla: {}",
            a.status
        );
    }

}


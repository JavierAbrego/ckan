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

/// Prefijo del fichero con el prompt de despliegue de una story.
///
/// # POR QUE VIVE AQUI Y NO EN EL WORKTREE
///
/// Porque `w` (la limpieza) BORRA EL WORKTREE ENTERO, asi que un prompt guardado
/// ahi se destruiria al limpiar y el usuario perderia su preparacion — y el orden
/// natural del ciclo es justo ese: se mergea, se limpia, y despues se despliega.
/// Tampoco en `/tmp`, que se lo lleva el sistema entre reinicios. Bajo
/// `XDG_STATE_HOME` es donde ckan ya guarda lo que tiene que durar.
///
/// Es un fichero POR STORY y no uno solo: dos stories preparadas a la vez son dos
/// despliegues distintos, y un fichero compartido haria que el segundo `p`
/// reescribiera el prompt que el primer pane todavia no ha leido.
const DEPLOY_PROMPT_PREFIX: &str = "deploy-";

/// Prefijo del fichero con el prompt de COMPROBACION DE PRODUCCION de una story.
///
/// Vive donde el del despliegue, y por las MISMAS dos razones —`w` borra el
/// worktree, `/tmp` se lo lleva el sistema—: es la colision que T15 ya descubrio y
/// pago.
///
/// Y es un prefijo DISTINTO, no el mismo fichero: sobre una misma story pueden
/// existir a la vez el prompt del despliegue y el de la comprobacion, con
/// contenidos que dicen cosas opuestas ("prepara un despliegue" contra "no escribas
/// nada"). Compartir nombre haria que `v` sobrescribiera el prompt que el pane de
/// `p` todavia no ha leido.
const PROD_CHECK_PROMPT_PREFIX: &str = "prodcheck-";

/// Extension del fichero del prompt. Es markdown porque lo que lleva dentro son
/// instrucciones para una sesion de Claude, que es quien lo lee.
const DEPLOY_PROMPT_EXT: &str = ".md";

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

/// Una story con Pull Request abierto, con lo que hace falta para volver a
/// preguntar por el.
///
/// Es un struct y no la clave sola porque leer los reviews necesita el worktree y
/// la rama, y esos datos vivian solo en el registro de asignaciones — que se poda
/// en cuanto el pane muere, o sea siempre. Guardarlos aqui es lo que hace que el
/// polling no dependa del pane; es el mismo motivo por el que `Assignment` guarda
/// mas que `story_key -> pane_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPr {
    /// El worktree desde el que se le pregunta a `gh`. Es una ruta y va como
    /// `String` por lo mismo que en `Assignment`: lo que se serializa es texto.
    pub worktree_path: String,
    /// La rama cuyo Pull Request se consulta.
    pub branch: String,
    /// LA URL DEL PULL REQUEST, si consta.
    ///
    /// # POR QUE ES `Option` Y NO UN `String` OBLIGATORIO
    ///
    /// Porque un formato tiene DOS DIRECCIONES, y la que le pasa a todos los
    /// usuarios en cada release es "el board escrito ayer, leido por la version de
    /// hoy". Con el campo OBLIGATORIO, todas las entradas escritas por las
    /// versiones anteriores dejarian de encajar en este struct y `published_compat`
    /// las descartaria una a una: cada story perderia su `⇧ PR open`, dejaria de
    /// poleearse, y `dropped_published` gritaria un aviso por cada una. Los dos
    /// comentarios que anticipaban este cambio desde T13 (ver `published_compat` y
    /// `dropped_published_in`) daban por hecho ese precio; con `Option` no hay
    /// precio que pagar — `serde` rellena `None` y las entradas viejas SIGUEN
    /// ENCAJANDO.
    ///
    /// Y ademas el tipo dice la verdad: `None` es "NO CONSTA la url", que es
    /// literalmente el estado de todos los boards escritos hasta hoy. No es una
    /// url vacia, y no se puede componer a partir de la rama — adivinar un dato que
    /// no consta es peor que perderlo, y aqui un valor inventado mandaria al
    /// usuario a un enlace equivocado ANTES DE UN DESPLIEGUE. Quien lo consuma
    /// (`orchestrator::deploy_prompt_for`) DICE que no consta en vez de callarlo.
    ///
    /// Se escribe donde ya se sabe con certeza —al publicar, con la url que `gh`
    /// acaba de imprimir— y no se vuelve a preguntar despues: sobre una story ya
    /// mergeada el pane lleva rato cerrado y `gh` costaria un proceso en el camino
    /// de una tecla.
    ///
    /// El `#[serde(default)]` es REDUNDANTE aqui y se queda como documentacion, no
    /// como mecanismo: serde rellena solo los `Option` ausentes. MEDIDO con las
    /// tres formas sobre `{"worktree_path":"/wt","branch":"feat/x"}` —el board
    /// viejo— con serde de verdad:
    ///
    /// ```text
    ///   Option + default   -> encaja
    ///   Option sin default -> encaja
    ///   String obligatorio -> NO encaja
    /// ```
    ///
    /// O sea que lo que compra la compatibilidad es el `Option`, no el atributo.
    /// Decirlo importa porque quien lo lea al reves creera que quitarlo rompe algo
    /// —no lo hace— y, peor, que ponerlo salvaria un campo obligatorio: no lo
    /// salva, `default` sobre un `String` daria la cadena VACIA, que es afirmar una
    /// url que nadie escribio.
    #[serde(default)]
    pub url: Option<String>,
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
    /// El ULTIMO motivo de bloqueo comentado en cada story, para no repetirlo.
    ///
    /// MEDIDO en la tarjeta del usuario: **once comentarios identicos seguidos**,
    /// uno por cada vez que la sesion reescribio su senal. Cada uno era un POST a
    /// Jira y una notificacion a todo el equipo, diciendo exactamente lo mismo que
    /// el anterior.
    ///
    /// Se guarda EL TEXTO y no un booleano ni una marca de tiempo: lo que decide
    /// si el comentario aporta algo es SI DICE ALGO DISTINTO. Un booleano
    /// silenciaria un bloqueo nuevo por haber comentado ya una vez, y una ventana
    /// de tiempo dejaria pasar el mismo texto repetido pasado un rato — que es
    /// justo lo que el usuario vio.
    ///
    /// Se persiste porque el registro tiene que sobrevivir a un reinicio de ckan:
    /// en memoria, cerrar y abrir volveria a publicar el mismo motivo.
    #[serde(default)]
    pub last_block_reason: HashMap<String, String>,
    /// El ULTIMO progreso `working` comentado en cada story, para no repetirlo.
    ///
    /// Mismo problema y misma solucion que `last_block_reason`: una sesion que
    /// escribe `working` cada vez que se para publicaria la misma frase una y otra
    /// vez. Se guarda el texto y se compara; se persiste por lo mismo.
    #[serde(default)]
    pub last_working_note: HashMap<String, String>,
    /// Panes a los que se les PIDIO que dijeran que esperan, y aun no han
    /// contestado.
    ///
    /// Se persiste, y esa es la correccion: vivia solo en memoria, asi que
    /// reiniciar ckan la vaciaba y la senal que esa sesion escribiera despues NO
    /// LA LEIA NADIE. MEDIDO con IK-2: la sesion escribio `done`, el fichero se
    /// consumio y la story se quedo sin push, sin Pull Request y sin mover — con
    /// el trabajo commiteado en su rama.
    ///
    /// Es la misma clase de defecto que `blocked` ya tenia resuelto: lo que decide
    /// si una senal se va a leer TIENE que sobrevivir al reinicio, porque la
    /// sesion escribe cuando termina, no cuando ckan esta mirando.
    #[serde(default)]
    pub awaiting_answer: Vec<String>,
    /// Panes cuya sesion YA DIJO `done`. Se guardan para NO volver a preguntarles.
    ///
    /// Una sesion que termino no tiene nada nuevo que decir: pedirle otra vez que
    /// documente que espera es el bucle que el usuario vio —el mismo aviso una y
    /// otra vez sobre una sesion cerrada—. Es el equivalente para `done` de lo que
    /// `blocked` ya hacia: una vez contestada, calla.
    ///
    /// Va por PANE_ID y no por story: es lo que el aviso maneja, y lo que
    /// identifica a ESTA sesion. Si el pane muere y se abre otro para la misma
    /// story (un re-arranque), el id nuevo no esta en la lista y se le vuelve a
    /// atender —que es lo correcto: es trabajo nuevo—.
    ///
    /// Se persiste por lo mismo que las otras marcas: un reinicio no puede hacer
    /// que ckan olvide que una sesion ya termino y se ponga a azuzarla.
    ///
    /// Que la publicacion de ese `done` saliera bien o mal es OTRA cosa: aunque
    /// falle el push o el PR, la sesion dijo que termino y no hay que seguir
    /// preguntandole. El usuario entra, ve que falta el PR y actua.
    #[serde(default)]
    pub finished: Vec<String>,
    /// Stories ya PUBLICADAS: hay Pull Request abierto, y por donde preguntar por
    /// sus reviews.
    ///
    /// Se guarda por la misma razon que `blocked` y no por otra: la barra de
    /// estado se sobrescribe en el siguiente refresco, asi que el badge de la
    /// tarjeta es el UNICO rastro que dura. Sin esto, una story con su PR abierto
    /// se veia en el tablero exactamente igual que una en curso.
    ///
    /// Va por `story_key` y NO por `pane_id`, al reves que `continuous` y
    /// `blocked`, y es DELIBERADO: publicar es lo ultimo que hace la sesion, asi
    /// que el caso normal —MEDIDO: tras cerrar el pane, `assignments.json` queda
    /// en `{"items":[]}`— es que el pane ya no exista. Mientras esto iba por
    /// `pane_id`, la marca solo se podia resolver cruzando el registro de
    /// asignaciones, que SI se poda contra los panes vivos: el badge desaparecia y,
    /// peor, `stories_awaiting_review` se quedaba sin ninguna story que pollear y
    /// el ciclo de review moria para siempre. Si un dato sobrevive al pane, lo que
    /// lo INDEXA tampoco puede depender del pane.
    ///
    /// Y por eso guarda MAS que la clave: el worktree y la rama por los que
    /// preguntar a `gh`. Es el mismo criterio que `Assignment`, y el motivo es el
    /// mismo — solo se conocen con certeza en el momento de publicar, y deducirlos
    /// despues seria adivinar. El registro de asignaciones NO puede ser esa fuente:
    /// se poda con el pane, que es justo lo que aqui hay que sobrevivir.
    ///
    /// Se lee con `published_compat` y no con el `Deserialize` de serie porque el
    /// formato CAMBIO: hasta esta version era una LISTA de `pane_id`. Un
    /// `#[serde(default)]` no cubre eso — el campo esta, con otra forma— y el
    /// fallo no se queda en el campo: `Store::load` hace `unwrap_or_default()`
    /// sobre el struct ENTERO, asi que un `published` viejo se llevaba por delante
    /// los nombres de las lanes, las notas, los prompts y las marcas de review del
    /// usuario. MEDIDO con un `board.json` de la version anterior: `lane_names[0]`
    /// pasaba de `"a"` a `""`, `continuous` a `[]` y `reviews` a `{}`.
    #[serde(default, deserialize_with = "published_compat")]
    pub published: HashMap<String, PublishedPr>,
    /// QUE marcas del formato viejo se descartaron al leer este board.
    ///
    /// Es un dato de la LECTURA, no del tablero: por eso no se serializa. En
    /// cuanto el board se vuelva a guardar ya estara en el formato nuevo y no
    /// habra nada que descartar, asi que persistirlo repetiria un aviso de algo
    /// que ya no existe.
    ///
    /// Existe porque el descarte de `published_compat` era SILENCIOSO, y un
    /// descarte silencioso es peor que no hacer nada: la story perdia su badge y
    /// dejaba de poleearse sin que el usuario se enterara de ninguna de las dos
    /// cosas. Aqui se guarda el HECHO y no el mensaje: redactarlo es de la
    /// interfaz, y este modulo es persistencia y no sabe de la barra. Quien lo
    /// convierte en aviso es `App::empty`, que es donde se llama a `Store::load`.
    #[serde(skip)]
    pub dropped_published: Dropped,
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
    /// Stories cuyo Pull Request YA ESTA MERGEADO.
    ///
    /// # ESTA MARCA ES LO QUE HACE EL MERGE IDEMPOTENTE
    ///
    /// Las otras tres marcas de review son informativas: si se perdieran, el ciclo
    /// siguiente las volveria a poner. Esta no. El merge es la primera escritura
    /// IRREVERSIBLE del proyecto y esta marca es lo que impide que un segundo `m`
    /// vuelva a pedirlo — se escribe ANTES de hablar con Jira (orden
    /// LOCAL-PRIMERO), asi que sobrevive a que Jira no conteste.
    ///
    /// Y NO es la unica defensa, a proposito: `merge_story` lee el `state` del PR
    /// antes de mergear, asi que un PR ya mergeado tampoco se vuelve a mergear
    /// aunque la marca se hubiera perdido. La marca ahorra la lectura y —lo que
    /// importa— hace que el tablero lo diga sin preguntar a nadie.
    ///
    /// Va por `story_key` como las demas marcas de review y por el mismo motivo: la
    /// noticia es de la tarjeta, y el pane de una story publicada suele estar
    /// cerrado mucho antes de que llegue el merge.
    ///
    /// La retirada la decide `set_published`, via `clear_reviews`: republicar
    /// escribe un Pull Request NUEVO, y lo que esta marca afirma es del anterior.
    #[serde(default)]
    pub merged: Vec<String>,
    /// Stories cuyo polling de reviews se PARO porque su worktree ya no existe.
    ///
    /// Es un estado PERMANENTE y por eso llega al disco, al reves que un fallo de
    /// red: sin esto, ckan lanzaba un `gh` por ciclo que fallaba siempre, se
    /// tragaba el error en silencio y la tarjeta seguia diciendo `⇧ PR open`
    /// indefinidamente. Un fallo permanente no se trata como uno transitorio.
    ///
    /// Va por `story_key` como las otras dos marcas de review, y por el mismo
    /// motivo: la noticia es de la tarjeta y el pane de una story publicada suele
    /// estar cerrado. Y tiene que sobrevivir al reinicio porque LA BARRA SE
    /// SOBRESCRIBE — un estado del que solo queda rastro en la barra es un estado
    /// que el usuario ve una vez y pierde.
    ///
    /// La retirada la decide `set_published`, via `clear_reviews`: republicar es
    /// exactamente el hecho que hace que esto deje de ser cierto, porque escribe
    /// un worktree nuevo. Es la regla de siempre — un aviso local solo se retira
    /// cuando el hecho que lo motivo ha dejado de ser cierto.
    #[serde(default)]
    pub polling_stopped: Vec<String>,
    /// Stories cuyo `pr merge` acabo SIN QUE CONSTE SI OCURRIO.
    ///
    /// # POR QUE ESTO EXISTE, Y POR QUE NO PODIA VIVIR EN LA BARRA
    ///
    /// Es el unico aviso del proyecto que dice "puede que la operacion irreversible
    /// se haya hecho, ve a mirar GitHub antes de reintentar", y hasta esta ronda su
    /// unico rastro era la barra de estado. La barra es EFIMERA POR DISENO —lo que
    /// costo T13— y ademas la pisaba el ciclo de reviews EN LA MISMA VUELTA del
    /// bucle: `GH_TIMEOUT` y `REVIEW_POLL` valen los dos 60 s, asi que todo merge
    /// que se colgara hasta el tope tenia su desenlace destruido garantizado, y el
    /// ambiguo es justo el lento. MEDIDO leyendo la pantalla: `merging …` en el
    /// primer frame, `checking reviews · 1 story…` en el siguiente, y
    /// `MERGE UNCONFIRMED` en NINGUNO.
    ///
    /// Los dos topes NO se tocan: el defecto no es que coincidan, es que un aviso
    /// irrenunciable viviera solo en un sitio efimero. Esta lista es el rastro
    /// durable, y de ella sale la marca `⚑` de la tarjeta.
    ///
    /// NO es la marca del merge: `merged` afirma que el Pull Request esta mergeado
    /// y esta afirma que NO SE SABE. Meterlas en la misma lista convertiria un "no
    /// consta" en un "hecho" —y de paso cortaria el `m` siguiente por idempotencia,
    /// que es una decision que aqui no se puede tomar: quien tiene que decidir es el
    /// usuario, mirando GitHub.
    ///
    /// Va por `story_key` como las demas marcas, y por el mismo motivo. La retirada
    /// la deciden `set_published` (via `clear_reviews`: hay un PR nuevo, lo que esto
    /// afirma es del anterior) y el merge que SI consta (`set_merged`: la duda se
    /// resolvio).
    #[serde(default)]
    pub merge_unconfirmed: Vec<String>,
    /// `(story_key, PaneKind)` -> pane que ckan abrio para esa story y ese uso.
    ///
    /// # DOS PANES CON VIDAS DISTINTAS SOBRE LA MISMA STORY
    ///
    /// El despliegue (`p`) y la comprobacion de produccion (`v`) abren cada uno el
    /// suyo, y los dos existen a la vez sobre la misma story: el recorrido normal
    /// es preparar, desplegar y DESPUES comprobar. Con un solo mapa por
    /// `story_key`, la comprobacion PISARIA al despliegue —el segundo `set` borra
    /// el primero— y `p` daria por preparado el pane que abrio `v`.
    ///
    /// # POR QUE UN ENUM EN LA CLAVE Y NO DOS MAPAS HERMANOS
    ///
    /// Porque el COMPILADOR EXIGE decir de que pane se habla. Con dos mapas,
    /// olvidarse de uno —en `clear_published`, en la poda, en un lector nuevo—
    /// COMPILA y el defecto sale en produccion; con la clave compuesta, olvidarse
    /// del `PaneKind` no compila. *Cerrar la raiz es mejor que documentar la
    /// trampa*, y esto es la raiz de la clase de defecto que ya costo un ciclo con
    /// las dos colas de review.
    ///
    /// # ES UN REGISTRO, NO UN FLAG DE "YA ESTA PREPARADO"
    ///
    /// La distincion importa y es la decision 11 de T15: *un flag que sustituye a
    /// una comprobacion se queda pegado*. Un `bool` aqui seguiria diciendo
    /// "preparado" en cuanto el usuario cerrara el pane a mano, que es lo primero
    /// que va a hacer — el ciclo entero de T15 termina con el usuario tomando el
    /// control de ese pane. Lo que se guarda es el UNICO dato que no se puede
    /// deducir despues: CUAL es el pane. Si sigue vivo se lo pregunta a tmux, y si
    /// el prompt sigue escrito se mira el disco.
    ///
    /// Va por `story_key` y no por `pane_id` por lo mismo que `published`: el hecho
    /// es de la STORY, y el pane es justamente lo que puede desaparecer.
    ///
    /// NO se poda con los panes en `Store::save`, igual que las demas entradas por
    /// `story_key`: podarla borraria el unico rastro de que el pane existio, y con
    /// el la idempotencia — `p` volveria a abrir un pane sobre una story ya
    /// preparada. Se retira con `clear_published`, que es cuando la preparacion
    /// deja de describir el trabajo que hay.
    ///
    /// # EL FORMATO EN DISCO Y SUS DOS DIRECCIONES
    ///
    /// Se sigue llamando `deploy_panes` en el JSON A PROPOSITO, y por la direccion
    /// que ocurre a TODOS los usuarios en cada release: el board escrito HOY leido
    /// por la version de MAÑANA —o por la de AYER, si el usuario vuelve atras—.
    /// Con la clave dentro del valor, un ckan anterior lee el mismo campo y saca
    /// un objeto que no encaja en su `HashMap<String, String>`; ese `Err` tumbaria
    /// el `Deserialize` del `Store` ENTERO y `Store::load` lo degrada a
    /// `unwrap_or_default()`, o sea que se llevaria lanes, notas y prompts por
    /// delante.
    ///
    /// Por eso el objeto de disco conserva la forma `story_key -> pane_id` para el
    /// despliegue —que es lo que la version anterior escribia y sabe leer— y los
    /// panes de la comprobacion viajan en un campo HERMANO (`prod_check_panes`),
    /// que las versiones anteriores IGNORAN sin enterarse (serde tira los campos
    /// desconocidos). Lo que se pierde al volver atras es el registro de los panes
    /// de `v`, que es un precio acotado —se abre uno nuevo— y no el board entero.
    ///
    /// El `PaneKind` vive en la CLAVE EN MEMORIA, que es donde impide el defecto:
    /// el disco es un detalle de serializacion y la costura la ata
    /// `PaneRegistry`.
    #[serde(default, flatten)]
    pub panes_by_kind: PaneRegistry,
    /// POR DONDE EMPIEZA el ciclo de review, para que el corte del presupuesto se
    /// reparta entre ARRANQUES y no solo dentro de uno.
    ///
    /// Un estado que decide el REPARTO tiene que llegar al disco. El reparto se
    /// arreglo rotando una lista ORDENADA por clave, y ese determinismo —que es lo
    /// que arregla la inanicion dentro de un proceso— la EMPEORA entre procesos:
    /// cada arranque volvia a empezar por la misma cabeza, asi que la cola no se
    /// preguntaba nunca. El `HashMap` de antes al menos variaba entre ejecuciones.
    ///
    /// MEDIDO con arranques REALES de `App` sobre el mismo `StateDir` —seis
    /// arranques, un ciclo cada uno, siete stories— antes de persistirlo:
    ///
    ///   reparto [(0,6),(1,6),(2,0),(3,0),(4,0),(5,0),(6,0)]
    ///
    /// que es EL MISMO reparto que el commit del arreglo documenta como el defecto
    /// de ANTES. Ver `app::App::review_cursor`.
    ///
    /// Es un `usize` con `#[serde(default)]` porque el formato tiene DOS
    /// DIRECCIONES: un board escrito por esta version lo lee una anterior sin
    /// enterarse —serde ignora los campos que no conoce— y uno escrito por una
    /// anterior lo lee esta arrancando por el principio, que es exactamente lo que
    /// hacia antes. Ninguna de las dos pierde nada mas que un punto de partida.
    ///
    /// Un valor fuera de rango tampoco rompe: `review_all` lo mete en rango con el
    /// modulo del total, asi que un board tocado a mano no puede saltarse ninguna
    /// story.
    #[serde(default)]
    pub review_cursor: usize,
    /// POR DONDE EMPIEZA el cupo de SEGUNDO PLANO, el de las stories ya
    /// aprobadas.
    ///
    /// Va aparte de `review_cursor` y no comparte con el porque son DOS COLAS
    /// distintas con DOS tamaños distintos: las que esperan veredicto se llevan el
    /// presupuesto entero y las aprobadas solo un cupo pequeño (ver
    /// `app::APPROVED_QUOTA`). Un unico cursor sobre dos listas de longitudes
    /// distintas rota mal las dos —el modulo de una no dice nada de la otra— y lo
    /// que se pierde es justo lo que el cursor existe para dar: que la cola de un
    /// ciclo sea la cabeza del siguiente. MEDIDO con 3 esperando y 5 aprobadas,
    /// 12 ciclos: compartido `[4,4,4,0,0]` —dos a CERO—, propio `[3,3,2,2,2]`.
    ///
    /// Llega al disco por lo mismo que el otro: es un estado que decide el
    /// REPARTO, y con el en memoria cada arranque volveria a mirar a las mismas
    /// aprobadas y un `DISMISSED` sobre la cola no llegaria nunca. MEDIDO por
    /// SONDA INVERTIDA con arranques REALES de `App` sobre el mismo `StateDir`
    /// —seis arranques, cinco aprobadas—: sin persistirlo, `[(0,6),(1,0),(2,0),
    /// (3,0),(4,0)]`, o sea LA MISMA las seis veces y cuatro a cero. Ver
    /// `app::tests::restarting_ckan_does_not_starve_the_background_queue_either`.
    ///
    /// `#[serde(default)]` por la misma razon de las DOS DIRECCIONES del formato,
    /// y un valor fuera de rango lo mete en rango el modulo del total.
    #[serde(default)]
    pub approved_cursor: usize,
}

fn default_order() -> Vec<usize> {
    (0..N_LANES).collect()
}

/// Lee `Store::published` tolerando el formato ANTERIOR, que era una lista de
/// `pane_id`.
///
/// La lista vieja se DESCARTA en vez de convertirse, y es deliberado: sus
/// entradas son `pane_id`, y lo que la version nueva necesita —la clave de la
/// story, su worktree y su rama— no esta ahi ni se puede deducir sin el registro
/// de asignaciones, que ya se habra podado. Inventar una clave a partir de un
/// `pane_id` seria adivinar, y el precio de descartar es acotado y visible: la
/// story pierde su `⇧ PR open` y deja de poleearse hasta que se vuelva a
/// publicar, que es un paso que el usuario da de todas formas.
///
/// Lo que NO se puede permitir es lo otro: que un campo con la forma vieja tumbe
/// la lectura del fichero ENTERO. `Store::load` degrada con `unwrap_or_default()`,
/// asi que ahi un board de la version anterior se llevaba por delante los nombres
/// de las lanes, las notas y los prompts del usuario. Un cambio de formato en un
/// campo no puede costar el resto del estado.
fn published_compat<'de, D>(d: D) -> Result<HashMap<String, PublishedPr>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Se lee a `Value` y se decide por la FORMA, no con un `untagged`: aquel
    // obliga a nombrar un tipo para la variante vieja cuyo contenido nadie lee, y
    // un campo que solo existe para que el compilador calle es un campo muerto.
    // Aqui la lista vieja ni se materializa.
    let v = serde_json::Value::deserialize(d)?;
    match v {
        // ENTRADA A ENTRADA, y no `from_value` sobre el objeto entero.
        //
        // Con la conversion en bloque, UN valor que no encajara en `PublishedPr`
        // devolvia `Err`, y ese `Err` tumbaba el `Deserialize` del `Store`
        // COMPLETO — que `Store::load` degrada con `unwrap_or_default()`. O sea
        // que la tolerancia de este lector cubria la forma EXTERIOR del campo y
        // no lo de dentro, y ahi el precio era el board entero: MEDIDO con
        // `{"RM-9":{"branch":"feat/rm-9"}}` (sin `worktree_path`), el tablero
        // salia `1 · (unnamed)`, sin notas y sin prompts, y la barra decia
        // `ready`. El caso cubierto avisaba y conservaba; el que no, callaba y
        // destruia.
        //
        // Y el disparador mas probable no es un usuario editando JSON A MANO: es
        // la ckan de la version SIGUIENTE. Un formato tiene DOS direcciones, y la
        // que ocurre a todos los usuarios en cada release es la segunda —el board
        // escrito hoy, leido por la version de manana—. Si `PublishedPr` ganara un
        // campo OBLIGATORIO, TODAS las entradas escritas por esta version dejarian
        // de encajar. Con la conversion en bloque eso se llevaba el board entero
        // por delante y sin avisar; entrada a entrada se pierden las marcas —que es
        // el precio acotado y ya aceptado— y el resto del estado sobrevive.
        //
        // EL CAMPO QUE ESTE COMENTARIO ANTICIPABA YA LLEGO —`PublishedPr::url`— Y
        // NO COSTO NADA, precisamente porque entro como `Option` con
        // `#[serde(default)]`: las entradas viejas siguen encajando, `serde` rellena
        // `None` y por aqui no se descarta ni una. La tolerancia de este lector
        // sigue haciendo falta para el campo obligatorio que venga algun dia, pero
        // el precio solo se paga si alguien elige pagarlo.
        serde_json::Value::Object(o) => Ok(o
            .into_iter()
            .filter_map(|(k, v)| {
                serde_json::from_value::<PublishedPr>(v)
                    .ok()
                    .map(|pr| (k, pr))
            })
            .collect()),
        // Una lista es el formato anterior; cualquier otra cosa es un fichero que
        // ya no reconocemos. Los dos degradan a vacio y NINGUNO tumba la lectura
        // del resto del board, que es lo que este lector existe para impedir.
        _ => Ok(HashMap::new()),
    }
}

/// QUE tiro `published_compat` sobre este mismo texto.
///
/// Va aparte del lector y no dentro porque un `deserialize_with` solo puede
/// devolver SU campo: el descarte es un dato del fichero entero y tiene que
/// llegar a un campo hermano. Se mira el JSON en crudo, que es exactamente lo que
/// el lector recibe.
///
/// Las dos funciones tienen que decidir LO MISMO: hay descarte exactamente
/// cuando `published_compat` deja fuera algo que el fichero traia. El reparto es
/// a proposito —alli se decide QUE se devuelve y aqui CUANTO se perdio— y la
/// equivalencia hay que mantenerla a mano en los TRES casos, que son estos:
///
///   - `published` NO es un objeto: se tira entero. Una lista es el formato
///     anterior y se sabe cuantas entradas traia; cualquier otra forma (un
///     escalar, un `null`) tambien se tira, pero cuantas habia no consta.
///   - `published` ES un objeto y alguna entrada no encaja en `PublishedPr`: se
///     tiran ESAS y el resto del board sobrevive. Aqui el numero SI se sabe,
///     porque se cuentan las que no encajan una a una.
///   - `published` es un objeto y todas encajan: no se tira nada.
///
/// El doc que habia aqui decia que "hay descarte si y solo si `published` existe
/// y no es un objeto". Era una premisa MEDIBLE escrita sin medir, y era FALSA:
/// una entrada mal formada DENTRO de un objeto tambien se descarta —antes se
/// llevaba el board entero por delante— y esto devolvia `Nothing`, o sea que no
/// avisaba de nada. MEDIDO con `{"RM-9":{"branch":"feat/rm-9"}}`: barra `ready`,
/// tablero `1 · (unnamed)`, notas y prompts perdidos, ni una palabra.
///
/// Lo que NO se puede unificar es el numero, y por eso `Dropped` tiene dos
/// variantes: de una lista y de un objeto se sabe cuantas entradas se fueron; de
/// un escalar no se sabe, y decir "1" seria inventar el dato. Un aviso que miente
/// es peor que ningun aviso, asi que ese caso se cuenta como descarte SIN cifra y
/// la frase lo dice de otra manera.
///
/// `published` AUSENTE, o un objeto cuyas entradas encajan todas, no tira nada:
/// no hay nada que contar y un aviso sin motivo es ruido. Una lista VACIA
/// tampoco: existia, pero no llevaba ninguna story dentro.
fn dropped_published_in(raw: &str) -> Dropped {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Object(o)) => match o.get("published") {
            None => Dropped::Nothing,
            // El MISMO criterio que `published_compat`, entrada a entrada: se
            // cuentan las que ese lector deja fuera. Es la unica forma de que las
            // dos no vuelvan a divergir — se pregunta lo mismo, con el mismo tipo
            // de destino, en vez de razonar aparte sobre que deberia encajar.
            //
            // Y por eso el recuento SOBREVIVE a que `PublishedPr` gane campos: si
            // algun dia le entra uno OBLIGATORIO, las entradas escritas por esta
            // version dejaran de encajar y esto las contara solas, sin que nadie
            // tenga que acordarse de tocar aqui.
            //
            // El campo que este comentario anticipaba —la url del Pull Request— ya
            // esta, y entro como `Option`: por eso aqui no cuenta ninguna. Es la
            // prueba de que las dos funciones siguen decidiendo lo mismo sin que
            // nadie las sincronice a mano.
            Some(serde_json::Value::Object(m)) => {
                let bad = m
                    .values()
                    .filter(|v| serde_json::from_value::<PublishedPr>((*v).clone()).is_err())
                    .count();
                if bad == 0 {
                    Dropped::Nothing
                } else {
                    Dropped::Marks(bad)
                }
            }
            Some(serde_json::Value::Array(a)) if a.is_empty() => Dropped::Nothing,
            Some(serde_json::Value::Array(a)) => Dropped::Marks(a.len()),
            // Ni objeto ni lista: `published_compat` tambien lo tira, asi que
            // callarlo seria el descarte silencioso de siempre. `null` entra aqui
            // igual que un escalar: el campo estaba escrito y ya no esta.
            Some(_) => Dropped::Unknown,
        },
        _ => Dropped::Nothing,
    }
}

/// PARA QUE abrio ckan un pane sobre una story.
///
/// # POR QUE ES UN ENUM Y NO DOS MAPAS HERMANOS
///
/// Porque son DOS PANES CON VIDAS DISTINTAS sobre la MISMA story —el del
/// despliegue (`p`) y el de la comprobacion de produccion (`v`)— y el registro
/// decide cual se reutiliza. Con dos mapas sueltos, olvidarse de uno COMPILA:
/// una poda que solo mire el primero, un `clear_published` que solo borre el
/// primero, un lector nuevo que solo lea el primero. Con el `PaneKind` en la
/// clave, olvidarse de decir DE QUE PANE se habla NO COMPILA.
///
/// *Cerrar la raiz es mejor que documentar la trampa.*
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneKind {
    /// El pane donde se PREPARO el despliegue (T15, tecla `p`).
    Deploy,
    /// El pane donde se COMPRUEBA produccion en solo lectura (T16, tecla `v`).
    ProdCheck,
}

/// Registro de los panes que ckan abrio, indexado por story Y por uso.
///
/// # LO QUE ESTE TIPO IMPIDE
///
/// Que un pane de un uso responda a la pregunta de otro. La API entera pide el
/// `PaneKind`, asi que no hay forma de preguntar "el pane de RM-9" a secas: hay
/// que decir cual.
///
/// # EL LECTOR ES TOLERANTE ENTRADA A ENTRADA
///
/// `deploy_panes` YA ESTA EN DISCO en los boards de todos los usuarios de T15, y
/// sus entradas son exactamente lo que hoy es `PaneKind::Deploy` — se leen como
/// tales, que es lo que ERAN. Un valor de forma rara dentro del objeto se
/// descarta SOLO EL, sin llevarse los hermanos ni el board: *un
/// `unwrap_or_default()` sobre un struct entero convierte un error de UN campo en
/// la perdida de TODOS*.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRegistry {
    /// El campo que YA ESCRIBIA T15, con su nombre y su forma intactos: una
    /// version anterior de ckan lo sigue leyendo sin enterarse de nada.
    #[serde(default, deserialize_with = "pane_map_compat")]
    deploy_panes: HashMap<String, String>,
    /// El campo NUEVO. Va aparte en el JSON —y no como una clave dentro del
    /// anterior— porque las versiones anteriores IGNORAN los campos que no
    /// conocen y en cambio TUMBAN los que conocen con otra forma. Ver el doc de
    /// `Store::panes_by_kind`.
    #[serde(default, deserialize_with = "pane_map_compat")]
    prod_check_panes: HashMap<String, String>,
}

/// Lee un mapa `story_key -> pane_id` tolerando entradas de forma desconocida.
///
/// Entrada a entrada, y no `from_value` sobre el objeto: con la conversion en
/// bloque UN valor raro devuelve `Err`, ese `Err` tumba el `Deserialize` del
/// `Store` COMPLETO y `Store::load` lo degrada con `unwrap_or_default()`. El
/// precio de una entrada mala seria el board entero —lanes, notas y prompts—, que
/// es el defecto que `published_compat` ya pago una vez.
///
/// Cualquier forma que no sea un objeto degrada a vacio: se pierde el registro de
/// los panes, que es acotado (se abre uno nuevo), y sobrevive el resto.
fn pane_map_compat<'de, D>(d: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Object(o) => Ok(o
            .into_iter()
            .filter_map(|(k, v)| match v {
                serde_json::Value::String(s) => Some((k, s)),
                _ => None,
            })
            .collect()),
        _ => Ok(HashMap::new()),
    }
}

impl PaneRegistry {
    /// EL UNICO indice: se pide la story Y el uso. No hay forma de preguntar sin
    /// decir cual.
    fn map(&self, kind: PaneKind) -> &HashMap<String, String> {
        match kind {
            PaneKind::Deploy => &self.deploy_panes,
            PaneKind::ProdCheck => &self.prod_check_panes,
        }
    }

    fn map_mut(&mut self, kind: PaneKind) -> &mut HashMap<String, String> {
        match kind {
            PaneKind::Deploy => &mut self.deploy_panes,
            PaneKind::ProdCheck => &mut self.prod_check_panes,
        }
    }

    /// El pane de esa story para ese uso, si consta alguno.
    pub fn get(&self, story_key: &str, kind: PaneKind) -> Option<&str> {
        self.map(kind).get(story_key).map(|s| s.as_str())
    }

    /// Anota el pane de esa story para ese uso, sustituyendo al anterior si lo
    /// habia: si el de antes murio, el que vale es el nuevo.
    pub fn set(&mut self, story_key: &str, kind: PaneKind, pane_id: &str) {
        self.map_mut(kind)
            .insert(story_key.to_string(), pane_id.to_string());
    }

    /// Retira TODO lo que consta de esa story, sea cual sea el uso.
    ///
    /// Existe porque hay un llamante —`clear_published`— cuyo hecho ("el Pull
    /// Request que estos panes describen ya no es el que hay") es cierto para los
    /// DOS, y escribirlo como dos llamadas dejaria expresable olvidarse de una
    /// cuando llegue un `PaneKind` mas. Recorre las variantes, asi que una nueva
    /// entra sola.
    pub fn remove_all(&mut self, story_key: &str) {
        for kind in [PaneKind::Deploy, PaneKind::ProdCheck] {
            self.map_mut(kind).remove(story_key);
        }
    }
}

/// Que se perdio al leer el `published` de un board de otra version.
///
/// No es un `usize` porque hay un caso en el que el numero NO SE SABE, y en un
/// `usize` ese caso solo se puede representar mintiendo —un 0 lo callaria, un 1
/// afirmaria una cifra que nadie conto—. Aqui es inexpresable: quien redacta el
/// aviso tiene que decidir que dice en cada caso.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dropped {
    /// El board no perdio ninguna marca de publicada. Es el defecto porque un
    /// `Store` que nadie leyo del disco no ha descartado nada.
    #[default]
    Nothing,
    /// El formato anterior: una lista de `pane_id`, con tantas marcas dentro.
    Marks(usize),
    /// `published` estaba escrito con una forma que no reconocemos. Se tiro, pero
    /// cuantas stories habia no consta.
    Unknown,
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
            published: HashMap::new(),
            dropped_published: Dropped::Nothing,
            reviews: HashMap::new(),
            changes_requested: Vec::new(),
            approved: Vec::new(),
            merged: Vec::new(),
            polling_stopped: Vec::new(),
            merge_unconfirmed: Vec::new(),
            panes_by_kind: PaneRegistry::default(),
            // Por el principio: es lo que hacia antes de persistirse, y sigue
            // siendo lo correcto para un board que nunca ha corrido un ciclo.
            review_cursor: 0,
            approved_cursor: 0,
            last_block_reason: HashMap::new(),
            last_working_note: HashMap::new(),
            awaiting_answer: Vec::new(),
            finished: Vec::new(),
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

    /// Ruta del fichero con el prompt de despliegue de una story:
    /// `<state>/ckan/deploy-<KEY>.md`. Composicion PURA, como `file()`.
    ///
    /// La clave se SANEA igual que el `pane_id` de una senal (`signal_name`) y por
    /// el mismo motivo: aqui se convierte en nombre de fichero, y una clave con
    /// `../` escribiria fuera del directorio de estado. Las claves de Jira son
    /// `RM-9`, o sea alfanumericas y un guion, asi que el saneado no cambia
    /// ninguna real; lo que hace es que no PUEDA cambiar ninguna.
    ///
    /// El guion SI se conserva, al reves que en `signal_name`: es la mitad de la
    /// clave (`RM-9` contra `RM9`) y quitarlo dejaria un nombre que el usuario no
    /// reconoce como suyo — y esta ruta se le ENSENA antes de aceptar, asi que
    /// tiene que poder leerla y verificarla.
    pub fn deploy_prompt(&self, story_key: &str) -> PathBuf {
        self.prompt_file(DEPLOY_PROMPT_PREFIX, story_key)
    }

    /// Ruta del fichero con el prompt de la COMPROBACION DE PRODUCCION de una
    /// story: `<state>/ckan/prodcheck-<KEY>.md`. Composicion PURA, como `file()`.
    ///
    /// Prefijo propio y no el del despliegue: los dos prompts pueden existir a la
    /// vez sobre la misma story y dicen cosas opuestas. Ver
    /// `PROD_CHECK_PROMPT_PREFIX`.
    pub fn prod_check_prompt(&self, story_key: &str) -> PathBuf {
        self.prompt_file(PROD_CHECK_PROMPT_PREFIX, story_key)
    }

    /// La composicion —y el SANEADO— de la ruta de un prompt, en UN solo sitio.
    ///
    /// Vive aparte porque hay DOS clases de prompt y el saneado es lo que impide
    /// que una clave con `../` escriba fuera del directorio de estado. Copiado en
    /// cada una, olvidarselo en la siguiente compilaria: *cerrar la raiz es mejor
    /// que documentar la trampa*.
    fn prompt_file(&self, prefix: &str, story_key: &str) -> PathBuf {
        let safe: String = story_key
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        self.dir()
            .join(format!("{}{}{}", prefix, safe, DEPLOY_PROMPT_EXT))
    }

    /// Escribe el prompt de despliegue de una story y devuelve DONDE quedo.
    ///
    /// Es el unico camino que crea ese fichero, y por eso vive aqui con los otros
    /// dos que escriben: la carpeta se crea justo antes (ver `ensure_dir`) y la
    /// escritura es ATOMICA —`.tmp` y `rename`— como la del board. Un prompt a
    /// medio escribir es peor que ninguno: la sesion leeria unas instrucciones
    /// cortadas y desplegaria con datos incompletos.
    ///
    /// Devuelve `None` si no se pudo escribir, y NO la ruta que habria tenido: si
    /// el fichero no esta, quien llama tiene que decirlo en vez de mandar al pane a
    /// leer algo que no existe.
    pub fn write_deploy_prompt(&self, story_key: &str, text: &str) -> Option<PathBuf> {
        self.write_prompt(self.deploy_prompt(story_key), text)
    }

    /// Escribe el prompt de la COMPROBACION DE PRODUCCION y devuelve DONDE quedo.
    ///
    /// Mismas propiedades que el del despliegue —atomica, `None` si no se pudo— y
    /// por las mismas razones. Lo que cambia es el fichero.
    pub fn write_prod_check_prompt(&self, story_key: &str, text: &str) -> Option<PathBuf> {
        self.write_prompt(self.prod_check_prompt(story_key), text)
    }

    /// La escritura ATOMICA de un prompt, en UN solo sitio.
    ///
    /// Vive aparte porque hay DOS clases de prompt y la atomicidad —`.tmp` y
    /// `rename`— es lo que impide que una sesion lea instrucciones cortadas. Con la
    /// escritura copiada, la segunda podia salir a medias sin que nada lo dijera.
    fn write_prompt(&self, p: PathBuf, text: &str) -> Option<PathBuf> {
        self.ensure_dir();
        let tmp = p.with_extension("md.tmp");
        std::fs::write(&tmp, text).ok()?;
        match std::fs::rename(&tmp, &p) {
            Ok(()) => Some(p),
            Err(_) => {
                // El `.tmp` huerfano no puede quedarse: no lo lee nadie, pero deja
                // basura con nombre de estado en el directorio del usuario.
                let _ = std::fs::remove_file(&tmp);
                None
            }
        }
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
                // Lo que el lector tolerante tiro, medido sobre el MISMO texto.
                // Se anota aqui y no dentro del lector porque un `deserialize_with`
                // solo puede devolver su campo; quien lo convierte en un aviso —y
                // quien materializa la conversion en disco para que el aviso no se
                // repita— es `app.rs`, que es quien tiene barra. Este modulo es
                // persistencia y no sabe de la interfaz.
                st.dropped_published = dropped_published_in(&s);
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
    /// `published`, `reviews`, `changes_requested`, `approved`, `merged` y
    /// `polling_stopped` NO se podan aqui, y no es un olvido: van por `story_key` y
    /// no por `pane_id`, asi que una lista de panes no dice nada de ellas. Podarlas contra los panes borraria
    /// justo el caso que existen para cubrir —la story publicada cuya sesion ya se
    /// cerro—, que es ademas el mas frecuente. Se retiran una a una con
    /// `clear_published` y `clear_reviews`, cuando el usuario vuelve a poner esa
    /// story a trabajar.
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

    /// Enciende el modo continuous de un pane, sin alternarlo.
    ///
    /// Idempotente a proposito, al reves que `toggle_continuous`: quien relanza
    /// una story tras "changes requested" quiere el modo ENCENDIDO, no cambiarlo
    /// —si ya lo estaba, togglear lo apagaria, que es lo contrario—. No duplica la
    /// entrada.
    pub fn set_continuous(&mut self, pane_id: &str) {
        if !self.is_continuous(pane_id) {
            self.continuous.push(pane_id.to_string());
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

    /// Si la sesion de este pane YA DIJO `done`.
    pub fn is_finished(&self, pane_id: &str) -> bool {
        self.finished.iter().any(|p| p == pane_id)
    }

    /// Marca que la sesion de este pane termino, para no volver a preguntarle.
    pub fn set_finished(&mut self, pane_id: &str) {
        if !self.is_finished(pane_id) {
            self.finished.push(pane_id.to_string());
        }
    }

    /// Si la story ya tiene Pull Request abierto.
    pub fn is_published(&self, story_key: &str) -> bool {
        self.published.contains_key(story_key)
    }

    /// Todas las stories con Pull Request abierto, con su worktree y su rama.
    ///
    /// Es LA PUERTA DE ENTRADA AL POLLING (`App::stories_awaiting_review`) y sale
    /// de aqui, no de cruzar el registro de asignaciones con nada: el registro se
    /// poda contra los panes vivos, y una story cuyo pane se cerro —el caso normal
    /// tras publicar— desapareceria de la lista y no se volveria a pollear nunca.
    pub fn published_stories(&self) -> Vec<(String, PublishedPr)> {
        self.published
            .iter()
            .map(|(k, pr)| (k.clone(), pr.clone()))
            .collect()
    }

    /// Anota que una story se publico, con el worktree y la rama por los que
    /// preguntar por sus reviews.
    ///
    /// Y BORRA EL RASTRO DEL REVIEW ANTERIOR, que no es un efecto de propina sino
    /// la razon de que las dos cosas sean UNA sola funcion. Publicar es el momento
    /// exacto en que lo que dijera el review viejo deja de ser cierto: describe un
    /// PR que ya no es el que hay. Mientras la limpieza estuvo en manos de quien
    /// llama, habia TRES caminos que republican y solo dos se acordaban — MEDIDO:
    /// tras un `CHANGES_REQUESTED`, arreglar y republicar sin tocar nada dejaba la
    /// tarjeta pintando `⚑ review changes` con el review viejo, y el ciclo
    /// siguiente volvia a comentar en Jira el MISMO review. Aqui olvidarse es
    /// inexpresable, que es el mismo estandar por el que `clear_reviews` es una
    /// funcion y no tres.
    ///
    /// Idempotente, igual que `set_blocked`: una senal repetida no puede duplicar
    /// la entrada. Republicar SI actualiza el worktree, la rama y la url, que es lo
    /// correcto — el PR nuevo puede salir de otra rama y tiene otra url.
    ///
    /// `url` es `Option` y llega desde fuera, no se compone aqui: `None` significa
    /// "no consta", y el unico sitio donde consta de verdad es la salida de `gh` en
    /// el momento de publicar. Ver `PublishedPr::url`.
    pub fn set_published(
        &mut self,
        story_key: &str,
        worktree_path: &str,
        branch: &str,
        url: Option<&str>,
    ) {
        self.published.insert(
            story_key.to_string(),
            PublishedPr {
                worktree_path: worktree_path.to_string(),
                branch: branch.to_string(),
                url: url.map(|u| u.to_string()),
            },
        );
        self.clear_reviews(story_key);
    }

    /// Retira la marca de publicada.
    ///
    /// Se llama al REACTIVAR el modo continuous sobre esa story: si el usuario
    /// vuelve a ponerla a trabajar, ya no esta simplemente "publicada y esperando
    /// revision" — es el mismo criterio con el que se retira el aviso de bloqueo,
    /// y por la misma regla: un aviso local solo se retira cuando el hecho que lo
    /// motivo ha dejado de ser cierto.
    ///
    /// NO limpia los reviews, al reves que `set_published`: quien la llama lo hace
    /// junto a `clear_reviews` porque ahi son dos hechos distintos —la sesion
    /// vuelve a trabajar— y no uno. Aqui el rastro se retira SIEMPRE que se
    /// republica, que es lo que ningun llamante podia garantizar.
    pub fn clear_published(&mut self, story_key: &str) {
        self.published.remove(story_key);
        // Y EL PANE DE DESPLIEGUE CON ELLA, en la misma llamada: lo que ese pane
        // tiene delante son las instrucciones para desplegar el Pull Request que
        // esta entrada describia, y quien llama aqui acaba de decir que ese Pull
        // Request ya no es el que hay. Dejar el registro puesto haria que `p` diera
        // por preparada una story cuyo prompt habla de otro despliegue.
        //
        // Va DENTRO y no en una linea al lado por lo mismo que `clear_reviews`
        // agrupa las suyas: con dos llamadas, olvidarse de esta compilaria.
        //
        // Y se van LOS DOS USOS: el de la comprobacion de produccion habla del
        // MISMO Pull Request que este llamante acaba de declarar sustituido, asi
        // que dejarlo puesto haria que `v` diera por comprobada una produccion
        // cuyo prompt describe otro despliegue.
        self.panes_by_kind.remove_all(story_key);
    }

    /// El pane que ckan abrio para esa story y ese uso, si consta alguno.
    ///
    /// `None` es "ckan no ha abierto ninguno", que NO es "el pane ya no esta": lo
    /// segundo se decide preguntandole a tmux por este id. Ver `panes_by_kind`.
    ///
    /// PIDE EL `PaneKind` y no lo adivina: el despliegue y la comprobacion tienen
    /// cada uno el suyo sobre la misma story, y responder con "el pane de RM-9" a
    /// secas es justo lo que este tipo existe para impedir.
    pub fn pane_for(&self, story_key: &str, kind: PaneKind) -> Option<&str> {
        self.panes_by_kind.get(story_key, kind)
    }

    /// Anota en que pane abrio ckan ese uso sobre esa story.
    ///
    /// Idempotente por construccion —es un mapa por clave— igual que
    /// `set_published`: preparar dos veces la misma story no puede dejar dos
    /// entradas. Preparar OTRA vez SI actualiza el pane, que es lo correcto: si el
    /// anterior murio, el que vale es el nuevo.
    pub fn set_pane_for(&mut self, story_key: &str, kind: PaneKind, pane_id: &str) {
        self.panes_by_kind.set(story_key, kind, pane_id);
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
        self.clear_review_marks(story_key);
        // El aviso de polling parado se va POR AQUI, con las demas marcas, y no
        // por su cuenta: `set_published` llama a esto, y republicar escribe un
        // worktree nuevo — o sea que el hecho que motivo el aviso (no habia
        // directorio desde el que preguntar) ha dejado de ser cierto. Tenerlo en
        // la misma funcion es lo que hace inexpresable retirar unas marcas y
        // dejarse esta, que es el defecto que `clear_reviews` existe para cerrar.
        //
        // Y va aqui y NO en `clear_review_marks`: aquella la llama tambien un
        // `DISMISSED`, que solo retira lo que la tarjeta afirma del Pull Request.
        // Un review descartado no devuelve un worktree borrado.
        self.polling_stopped.retain(|k| k != story_key);
        // LA MARCA DEL MERGE TAMBIEN, y por el mismo criterio: lo que afirma es
        // del Pull Request ANTERIOR, y quien llama a esto (`set_published`) acaba
        // de registrar uno nuevo. Dejarla puesta pintaria `⇧ merged` sobre un PR
        // recien abierto y —peor— haria que `m` sobre esa story se creyera ya
        // hecha.
        //
        // Y NO va en `clear_review_marks`: un `DISMISSED` retira el veredicto de un
        // review, y un review descartado no des-mergea nada. Esa es exactamente la
        // frontera entre las dos funciones.
        self.merged.retain(|k| k != story_key);
        // Y LA DUDA DEL MERGE, por el mismo criterio que la marca de arriba: lo que
        // afirma es del Pull Request ANTERIOR, y quien llama a esto acaba de
        // registrar uno nuevo. Dejarla puesta mandaria al usuario a mirar en GitHub
        // el desenlace de un merge que ya no es el suyo.
        self.merge_unconfirmed.retain(|k| k != story_key);
    }

    /// Retira las dos marcas VISIBLES del review —cambios pedidos y aprobada— sin
    /// tocar la marca de agua.
    ///
    /// Va aparte de `clear_reviews` porque hay un caso que necesita justo esta
    /// mitad: un `DISMISSED` que retira el ultimo pronunciamiento. Ahi lo que la
    /// tarjeta AFIRMA ha dejado de ser cierto —el revisor retiro lo que dijo—
    /// pero HASTA DONDE SE LEYO sigue siendo verdad, y borrar la marca de agua
    /// haria que ese mismo review se releyera cada ciclo para volver a no hacer
    /// nada.
    ///
    /// Las dos se retiran JUNTAS y no una segun el caso: son el veredicto del
    /// ultimo review y se excluyen entre si (ver `set_changes_requested`), asi que
    /// cuando ese veredicto se retira no queda ninguna de las dos en pie. Que
    /// vayan en una funcion y no en dos lineas sueltas es lo que hace inexpresable
    /// retirar la que se recuerda y dejarse la otra — y la que se olvidaba era
    /// justo `approved`, la que miente.
    pub fn clear_review_marks(&mut self, story_key: &str) {
        self.changes_requested.retain(|k| k != story_key);
        self.approved.retain(|k| k != story_key);
    }

    /// Si el Pull Request de esa story YA ESTA MERGEADO.
    pub fn is_merged(&self, story_key: &str) -> bool {
        self.merged.iter().any(|k| k == story_key)
    }

    /// Anota que el Pull Request de esa story ya esta mergeado, y dice SI ES
    /// NUEVO.
    ///
    /// Devuelve `false` cuando ya estaba anotado, igual que `stop_polling`, y aqui
    /// no es solo para no repetir un aviso: ES EL GUARDA DE LA IDEMPOTENCIA. Quien
    /// llama lo mira ANTES de invocar `pr merge`, asi que un segundo `m` sobre la
    /// misma story no llega a lanzar el proceso.
    ///
    /// Anotar y preguntar son LA MISMA LLAMADA a proposito: con un `is_merged` y un
    /// `set_merged` sueltos, olvidarse de comprobar antes de escribir compilaria —y
    /// lo que se dispararia por ese olvido es la unica operacion que no se deshace.
    pub fn set_merged(&mut self, story_key: &str) -> bool {
        if self.is_merged(story_key) {
            return false;
        }
        self.merged.push(story_key.to_string());
        // Y LA DUDA SE RETIRA AQUI, en la misma llamada: si un merge posterior SI
        // consta, lo que `merge_unconfirmed` pedia —ir a mirar GitHub— ya esta
        // contestado, y dejar el `⚑` puesto mandaria al usuario a comprobar algo
        // que la tarjeta acaba de afirmar. Es la regla de siempre: un aviso local
        // se retira cuando el hecho que lo motivo deja de ser cierto.
        //
        // Va DENTRO de `set_merged` y no en una linea suelta al lado por lo mismo
        // que `clear_reviews` agrupa las suyas: con dos llamadas, olvidarse de esta
        // compilaria y dejaria una tarjeta que dice `⇧ merged` y `⚑` a la vez.
        self.merge_unconfirmed.retain(|k| k != story_key);
        true
    }

    /// Si el ultimo `pr merge` de esa story acabo SIN QUE CONSTE si ocurrio.
    pub fn merge_unconfirmed(&self, story_key: &str) -> bool {
        self.merge_unconfirmed.iter().any(|k| k == story_key)
    }

    /// Anota que el `pr merge` de esa story quedo EN EL AIRE, y dice SI ES NUEVO.
    ///
    /// Devuelve `false` cuando ya estaba anotado, igual que `stop_polling` y
    /// `set_merged`: quien llama tiene que saber si hay que guardar.
    ///
    /// NO corta el `m` siguiente, al reves que `set_merged`, y es deliberado: lo
    /// que esto afirma es que NO SE SABE, y convertir una duda en un freno decidiria
    /// por el usuario justo lo que el aviso le pide decidir a el mirando GitHub.
    pub fn set_merge_unconfirmed(&mut self, story_key: &str) -> bool {
        if self.merge_unconfirmed(story_key) {
            return false;
        }
        self.merge_unconfirmed.push(story_key.to_string());
        true
    }

    /// Si el polling de esa story esta PARADO porque su worktree desaparecio.
    pub fn polling_stopped(&self, story_key: &str) -> bool {
        self.polling_stopped.iter().any(|k| k == story_key)
    }

    /// Anota que el polling de esa story se paro, y dice SI ES NUEVO.
    ///
    /// Devuelve `false` cuando ya estaba anotado, y eso es lo que hace que el
    /// aviso se diga UNA vez y no en cada ciclo: el estado es estable, asi que
    /// sin esto la barra repetiria la misma frase cada minuto para siempre. La
    /// tarjeta, que es el rastro durable, la lleva igual desde la primera.
    pub fn stop_polling(&mut self, story_key: &str) -> bool {
        if self.polling_stopped(story_key) {
            return false;
        }
        self.polling_stopped.push(story_key.to_string());
        true
    }

    /// Retira el aviso de polling parado, y dice SI HABIA ALGO QUE RETIRAR.
    ///
    /// Existe aparte de `clear_reviews` —que se lo lleva junto a las demas
    /// marcas— porque el hecho que lo retira es OTRO: aquella la llama republicar,
    /// y esta la llama el polling al encontrar el worktree otra vez en su sitio.
    /// Son dos poblaciones distintas y meterlas en la misma llamada pondria a este
    /// camino a borrar tambien la marca de agua y el veredicto del review, que
    /// aqui siguen siendo ciertos: el worktree ha vuelto, el review no ha
    /// cambiado.
    ///
    /// Devuelve si retiro algo por lo mismo que `stop_polling` devuelve si anoto:
    /// quien llama tiene que saber si hay que guardar, y `polling_stopped` es un
    /// estado que decide si algo se vuelve a procesar, asi que tiene que llegar al
    /// disco.
    pub fn clear_polling_stopped(&mut self, story_key: &str) -> bool {
        if !self.polling_stopped(story_key) {
            return false;
        }
        self.polling_stopped.retain(|k| k != story_key);
        true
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
        // El contador se queda ademas del que da `Scratch`: este nombre lo leen
        // los mensajes de fallo de estos tests.
        let n = N.fetch_add(1, Ordering::Relaxed);
        // `into_kept` porque el guarda de esta ruta es `ProbeRoot`, que ya la
        // borra en su propio `Drop`. Dos guardas sobre el mismo directorio
        // borrarian dos veces, y el primero en morir se lo llevaria antes de
        // tiempo.
        // `reserved` y no `new`: varios de estos tests miden que componer o leer
        // una ruta NO crea nada en disco, y para eso el directorio tiene que no
        // existir todavia. Ver `Scratch::reserved`.
        let p = crate::testtmp::Scratch::reserved(&format!("store-tests-{}-{}", name, n))
            .into_kept();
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
        let scratch = crate::testtmp::Scratch::new("store-reviews");
        let dir = scratch.path();
        let state = StateDir::at(dir);

        let mut s = Store::default();
        s.set_blocked("%17");
        // La marca de publicada PRIMERO: se lleva por delante el rastro de review
        // de esa story (ver `set_published`), asi que anotarla despues borraria lo
        // que este test viene a medir. Es el orden real de produccion: se publica
        // y DESPUES llegan los reviews.
        s.set_published("RM-9", "/wt/rm-9", "feat/rm-9", None);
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
        // LA MARCA DE PUBLICADA TAMBIEN, y con el worktree y la rama INTACTOS: es
        // la puerta de entrada al polling, y sin ella la story deja de poleearse
        // en cuanto el usuario cierra el pane — que es lo normal tras publicar.
        assert!(
            back.is_published("RM-9"),
            "la marca de publicada no puede morir con el pane"
        );
        assert_eq!(
            back.published_stories(),
            vec![(
                "RM-9".to_string(),
                PublishedPr {
                    worktree_path: "/wt/rm-9".into(),
                    branch: "feat/rm-9".into(),
                    // La sembro `set_published` sin url (ver arriba), asi que aqui
                    // tiene que salir `None`: "no consta" tambien tiene que
                    // sobrevivir a la poda, o el prompt de despliegue afirmaria
                    // una url que nadie guardo.
                    url: None,
                }
            )],
            "el polling necesita el worktree y la rama, no solo la clave"
        );
    }

    #[test]
    fn the_deploy_pane_and_the_prod_check_pane_of_one_story_never_overwrite_each_other() {
        // LO QUE EL `PaneKind` EXISTE PARA IMPEDIR: dos panes con vidas distintas
        // sobre la MISMA story. Con un solo mapa por `story_key`, el segundo `set`
        // borraba el primero y `p` daba por preparado el pane que abrio `v`.
        let mut s = Store::default();
        s.set_pane_for("RM-9", PaneKind::Deploy, "%10");
        s.set_pane_for("RM-9", PaneKind::ProdCheck, "%11");
        assert_eq!(s.pane_for("RM-9", PaneKind::Deploy), Some("%10"));
        assert_eq!(s.pane_for("RM-9", PaneKind::ProdCheck), Some("%11"));

        // Y CADA UNO SE REEMPLAZA SOLO A SI MISMO: volver a preparar el despliegue
        // no puede tocar el pane de la comprobacion.
        s.set_pane_for("RM-9", PaneKind::Deploy, "%20");
        assert_eq!(s.pane_for("RM-9", PaneKind::Deploy), Some("%20"));
        assert_eq!(
            s.pane_for("RM-9", PaneKind::ProdCheck),
            Some("%11"),
            "reabrir el despliegue no puede pisar el pane de la comprobacion"
        );

        // Y AL REPUBLICAR SE VAN LOS DOS: el Pull Request que los dos prompts
        // describen ya no es el que hay.
        s.clear_published("RM-9");
        assert_eq!(s.pane_for("RM-9", PaneKind::Deploy), None);
        assert_eq!(s.pane_for("RM-9", PaneKind::ProdCheck), None);
    }

    #[test]
    fn a_board_written_by_t15_keeps_every_deploy_pane_and_reads_them_as_deploy() {
        // LA MIGRACION, y es la direccion que le pasa a TODOS los usuarios en esta
        // release: `deploy_panes` YA ESTA EN DISCO. Sus entradas son lo que hoy es
        // `PaneKind::Deploy` —es lo que ERAN— y no se puede descartar NINGUNA: con
        // el registro perdido, `p` abriria un SEGUNDO pane sobre una story ya
        // preparada.
        //
        // El JSON es el que escribia T15, palabra por palabra, con lo demas del
        // usuario dentro para comprobar que tampoco se lo lleva por delante.
        let raw = r#"{"lane_names":["a","","","","","","","",""],
            "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
            "continuous":["%17"],"published":{},
            "deploy_panes":{"RM-9":"%40","VT-104":"%41"}}"#;
        let st: Store = serde_json::from_str(raw).expect("un board de T15 se lee");
        assert_eq!(
            st.pane_for("RM-9", PaneKind::Deploy),
            Some("%40"),
            "las entradas viejas son panes de DESPLIEGUE"
        );
        assert_eq!(st.pane_for("VT-104", PaneKind::Deploy), Some("%41"));
        // NINGUNA se descarta: las dos siguen ahi.
        assert_eq!(
            st.panes_by_kind.map(PaneKind::Deploy).len(),
            2,
            "no se puede perder ni un pane de los que ya constaban"
        );
        // Y no se leen como panes de comprobacion, que seria adivinar: T15 no
        // abrio ninguno.
        assert_eq!(st.pane_for("RM-9", PaneKind::ProdCheck), None);
        // Y LO DEL USUARIO, INTACTO.
        assert_eq!(st.lane_names.first().map(|s| s.as_str()), Some("a"));
        assert_eq!(st.continuous, vec!["%17".to_string()]);
    }

    #[test]
    fn the_board_this_version_writes_is_still_readable_by_the_previous_one() {
        // LA OTRA DIRECCION, la que se olvida: el board escrito HOY leido por la
        // ckan de AYER. Es lo que le pasa a un usuario que vuelve atras, y aqui
        // decidio el nombre del campo en disco.
        //
        // Se representa el lector ANTERIOR con su tipo exacto —el `HashMap<String,
        // String>` que T15 tenia en `Store::deploy_panes`— y se comprueba que el
        // JSON de hoy sigue encajando en el. Si los panes de la comprobacion
        // hubieran entrado DENTRO de `deploy_panes`, aqui saldria `Err`, y ese
        // `Err` tumba el `Deserialize` del `Store` entero: `Store::load` lo degrada
        // con `unwrap_or_default()` y el usuario pierde lanes, notas y prompts.
        #[derive(Deserialize)]
        struct T15Store {
            lane_names: Vec<String>,
            #[serde(default)]
            deploy_panes: HashMap<String, String>,
        }
        let mut s = Store::default();
        s.lane_names[0] = "a".into();
        s.set_pane_for("RM-9", PaneKind::Deploy, "%40");
        s.set_pane_for("RM-9", PaneKind::ProdCheck, "%50");
        let raw = serde_json::to_string(&s).expect("el board de hoy se serializa");

        let old: T15Store =
            serde_json::from_str(&raw).expect("la version ANTERIOR tiene que seguir leyendo esto");
        assert_eq!(
            old.deploy_panes.get("RM-9").map(|s| s.as_str()),
            Some("%40"),
            "el pane de despliegue le llega a la version anterior tal cual"
        );
        assert_eq!(
            old.lane_names.first().map(|s| s.as_str()),
            Some("a"),
            "y lo demas del usuario tambien"
        );
        // Y LA VUELTA COMPLETA: hoy -> ayer -> HOY. Lo que esta version escribe lo
        // vuelve a leer ella misma con los dos usos separados.
        let back: Store = serde_json::from_str(&raw).expect("y esta version se relee");
        assert_eq!(back.pane_for("RM-9", PaneKind::Deploy), Some("%40"));
        assert_eq!(back.pane_for("RM-9", PaneKind::ProdCheck), Some("%50"));
    }

    #[test]
    fn one_bad_pane_entry_never_costs_the_others_nor_the_board() {
        // TOLERANTE ENTRADA A ENTRADA. Un `unwrap_or_default()` sobre el struct
        // entero convertiria un error de UNA entrada en la perdida de TODO: el
        // `Err` de un campo tumba el `Deserialize` del `Store` completo y
        // `Store::load` lo degrada a vacio.
        let raw = r#"{"lane_names":["a","","","","","","","",""],
            "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
            "deploy_panes":{"RM-9":"%40","VT-104":{"pane":"%41"}},
            "prod_check_panes":{"RM-9":"%50"}}"#;
        let st: Store = serde_json::from_str(raw).expect("una entrada rara no tumba el board");
        assert_eq!(st.pane_for("RM-9", PaneKind::Deploy), Some("%40"));
        assert_eq!(st.pane_for("VT-104", PaneKind::Deploy), None);
        assert_eq!(st.pane_for("RM-9", PaneKind::ProdCheck), Some("%50"));
        assert_eq!(
            st.lane_names.first().map(|s| s.as_str()),
            Some("a"),
            "y el resto del board sobrevive, que es lo que este lector existe para impedir"
        );
    }

    #[test]
    fn a_board_from_the_previous_version_never_costs_the_rest_of_the_state() {
        // `published` CAMBIO DE FORMA: era una lista de `pane_id` y ahora es un
        // mapa por `story_key`. Sin el lector tolerante, ese campo tumbaba la
        // lectura del fichero ENTERO —`Store::load` degrada con
        // `unwrap_or_default()`— y el usuario perdia en silencio los nombres de sus
        // lanes, sus notas, sus prompts y las marcas de review de sus tarjetas.
        //
        // MEDIDO con la version anterior del lector: `lane_names[0]` pasaba de
        // `"a"` a `""`, `continuous` de `["%17"]` a `[]` y `reviews` de
        // `{"RM-9":"r1"}` a `{}`. Un cambio de formato en un campo no puede costar
        // el resto del estado.
        //
        // El JSON es el que escribia la version anterior, palabra por palabra.
        let raw = r#"{"lane_names":["a","","","","","","","",""],
            "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],
            "pane_lane":{"%17":2},"notes":{},"continuous":["%17"],"blocked":[],
            "published":["%17"],"reviews":{"RM-9":"r1"},
            "changes_requested":["RM-9"],"approved":[]}"#;
        let st: Store = serde_json::from_str(raw).expect("un board de la version anterior se lee");

        // LO DEL USUARIO, INTACTO. Es lo que este test protege.
        assert_eq!(st.lane_names.first().map(|s| s.as_str()), Some("a"));
        assert_eq!(st.pane_lane.get("%17"), Some(&2));
        assert_eq!(st.continuous, vec!["%17".to_string()]);
        assert_eq!(st.last_review("RM-9"), Some("r1"));
        assert!(st.wants_changes("RM-9"));

        // Y la lista vieja se descarta: sus entradas son `pane_id`, y la clave de
        // la story, el worktree y la rama que el polling necesita no estan ahi.
        // Inventarlos seria adivinar; el precio de descartar es que esa story
        // pierde su marca hasta que se vuelva a publicar.
        assert!(
            st.published.is_empty(),
            "un pane_id no se puede convertir en una story con worktree y rama: {:?}",
            st.published
        );

        // SONDA DE CONTROL: el formato NUEVO si se lee entero. Sin ella, un lector
        // que devolviera siempre el mapa vacio pasaria el assert de arriba.
        //
        // Y ESTE JSON ES ADEMAS EL DE LA VERSION SIN `url`, palabra por palabra: es
        // la OTRA direccion del formato —el board escrito ayer, leido por la ckan
        // de hoy—, que es la que le pasa a TODOS los usuarios en cada release. La
        // entrada tiene que seguir encajando y la url tiene que salir `None`, no
        // una cadena vacia: "no consta" y "vacia" son cosas distintas, y con el
        // campo obligatorio esta entrada se habria descartado entera.
        let now = r#"{"lane_names":["","","","","","","","",""],
            "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
            "published":{"RM-9":{"worktree_path":"/wt","branch":"feat/rm-9"}}}"#;
        let st: Store = serde_json::from_str(now).expect("el formato nuevo se lee");
        assert_eq!(
            st.published_stories(),
            vec![(
                "RM-9".to_string(),
                PublishedPr {
                    worktree_path: "/wt".into(),
                    branch: "feat/rm-9".into(),
                    url: None,
                }
            )]
        );
        // Y CON LA URL PUESTA se lee tal cual, que es la sonda de que el `None` de
        // arriba viene de que el campo NO ESTABA y no de un lector que lo ignore.
        let with_url = r#"{"lane_names":["","","","","","","","",""],
            "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
            "published":{"RM-9":{"worktree_path":"/wt","branch":"feat/rm-9",
            "url":"https://github.com/me/repo/pull/42"}}}"#;
        let st: Store = serde_json::from_str(with_url).expect("con url tambien se lee");
        assert_eq!(
            st.published.get("RM-9").and_then(|p| p.url.as_deref()),
            Some("https://github.com/me/repo/pull/42")
        );
    }

    #[test]
    fn what_makes_the_old_board_fit_is_the_option_and_not_the_attribute() {
        // LO QUE COMPRA LA COMPATIBILIDAD ES EL `Option`, y esto lo ata con serde de
        // verdad sobre la entrada REAL del board viejo.
        //
        // Importa decirlo porque el doc-comment de `PublishedPr::url` lleva un
        // `#[serde(default)]` que es REDUNDANTE, y quien lo lea al reves creera dos
        // cosas falsas: que quitarlo rompe la compatibilidad (no la rompe) y —peor—
        // que ponerlo salvaria un campo OBLIGATORIO. No lo salva de nada util:
        // `default` sobre un `String` da la cadena VACIA, que es afirmar una url que
        // nadie escribio, y este proyecto ya decidio que "no consta" y "vacia" son
        // cosas distintas.
        //
        // Las tres formas se declaran AQUI, no se importan: lo que se mide es que
        // serde se comporta como el comentario dice, no la definicion de `store.rs`.
        let old = r#"{"worktree_path":"/wt","branch":"feat/rm-9"}"#;

        #[derive(Deserialize)]
        struct WithDefault {
            #[allow(dead_code)]
            branch: String,
            #[serde(default)]
            url: Option<String>,
        }
        #[derive(Deserialize)]
        struct WithoutDefault {
            #[allow(dead_code)]
            branch: String,
            url: Option<String>,
        }
        #[derive(Deserialize)]
        struct Mandatory {
            #[allow(dead_code)]
            branch: String,
            #[allow(dead_code)]
            url: String,
        }

        assert_eq!(
            serde_json::from_str::<WithDefault>(old).map(|v| v.url).ok(),
            Some(None),
            "con `Option` y `default`, el board viejo encaja y la url queda en `None`"
        );
        assert_eq!(
            serde_json::from_str::<WithoutDefault>(old).map(|v| v.url).ok(),
            Some(None),
            "y SIN el atributo TAMBIEN: serde rellena los `Option` ausentes solo, \
             asi que el atributo es documentacion y no mecanismo"
        );
        // Y LA SONDA QUE HACE QUE ESTO MIDA ALGO: el campo OBLIGATORIO no encaja.
        // Sin ella, las dos comprobaciones de arriba pasarian aunque serde aceptara
        // cualquier cosa.
        assert!(
            serde_json::from_str::<Mandatory>(old).is_err(),
            "un campo obligatorio NO puede encajar en el board viejo: es justo el \
             coste que `Option` evita, y toda la entrada se habria descartado"
        );

        // Y EL PRECIO REAL de aquel camino, para que quede escrito: `published_compat`
        // descarta ENTRADA A ENTRADA lo que no encaja, asi que con el campo
        // obligatorio la story habria perdido su marca y su polling.
        //
        // El JSON lleva los campos que `Store` exige de verdad: uno recortado a
        // `published` a secas NO LO PARSEA ckan —falla por `lane_names`— y el test
        // estaria midiendo su propia sonda mal escrita en vez del producto. Con
        // `board.json` esto ha caido nueve veces.
        let raw = r#"{"lane_names":["","","","","","","","",""],"prompts":[],
            "pane_lane":{},"notes":{},
            "published":{"RM-9":{"branch":"feat/rm-9"}}}"#;
        let st: Store = serde_json::from_str(raw).expect("el lector tolerante no se cae");
        assert!(
            st.published.is_empty(),
            "sonda: una entrada que NO encaja si se descarta, que es lo que le habria \
             pasado a todas con un campo obligatorio"
        );
        assert_eq!(
            dropped_published_in(raw),
            Dropped::Marks(1),
            "y se CUENTA, para que alguien pueda decirlo"
        );
    }

    #[test]
    fn what_the_old_format_dropped_is_counted_so_someone_can_say_it() {
        // El descarte de `published_compat` es correcto —de un `pane_id` no salen
        // la clave, el worktree ni la rama— pero era SILENCIOSO, y un descarte
        // silencioso es peor que no hacer nada. Este modulo no redacta el aviso:
        // no sabe de la barra. Lo que hace es dejar el HECHO donde `app.rs` pueda
        // leerlo, y esto lo mide DESDE EL DISCO, que es el camino real.
        let dir = probe_root("dropped-count");
        let state = StateDir::at(&*dir);
        let _ = std::fs::create_dir_all(state.file("x").parent().expect("tiene padre"));

        // Board de la version anterior, con DOS panes publicados y datos que no
        // son ASCII en las lanes: el recuento no puede costar el resto del board.
        std::fs::write(
            state.file("board.json"),
            r#"{"lane_names":["MIS LANES CON Ñ","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],
                "pane_lane":{"%17":2},"notes":{},"continuous":["%17"],"blocked":["%18"],
                "published":["%17","%18"],"reviews":{"RM-9":"r1"},
                "changes_requested":["RM-9"],"approved":[]}"#,
        )
        .expect("el test necesita escribir su board");

        let st = Store::load(&state);
        assert_eq!(
            st.dropped_published,
            Dropped::Marks(2),
            "dos entradas viejas se tiraron y hay que poder decirlo"
        );
        // Y el resto del board, intacto: el recuento se lee del mismo texto y no
        // puede cobrarse nada.
        assert_eq!(st.lane_names[0], "MIS LANES CON Ñ");
        assert!(st.is_continuous("%17"));
        assert!(st.is_blocked("%18"));
        assert_eq!(st.last_review("RM-9"), Some("r1"));

        // SONDA DE CONTROL 1: el formato NUEVO no descarta nada.
        std::fs::write(
            state.file("board.json"),
            r#"{"lane_names":["","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                "published":{"RM-9":{"worktree_path":"/wt","branch":"feat/rm-9"}}}"#,
        )
        .expect("el test necesita escribir su board");
        let st = Store::load(&state);
        assert_eq!(
            st.dropped_published,
            Dropped::Nothing,
            "el formato nuevo no tira nada"
        );
        assert_eq!(st.published_stories().len(), 1, "y si se lee");

        // SONDA DE CONTROL 2: una lista VACIA del formato viejo tampoco. No se
        // perdio ninguna story, asi que no hay nada que contar — ni que avisar.
        std::fs::write(
            state.file("board.json"),
            r#"{"lane_names":["","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                "published":[]}"#,
        )
        .expect("el test necesita escribir su board");
        assert_eq!(
            Store::load(&state).dropped_published,
            Dropped::Nothing,
            "una lista vacia no perdio ninguna story"
        );

        // SONDA DE CONTROL 3: `published` AUSENTE. El `#[serde(default)]` ni
        // siquiera llama al lector, asi que no hay descarte que contar.
        std::fs::write(
            state.file("board.json"),
            r#"{"lane_names":["","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{}}"#,
        )
        .expect("el test necesita escribir su board");
        assert_eq!(
            Store::load(&state).dropped_published,
            Dropped::Nothing,
            "un campo que no estaba no se perdio"
        );
    }

    #[test]
    fn a_published_that_is_neither_list_nor_object_is_dropped_out_loud_too() {
        // La regla del lector y la del recuento tienen que decidir LO MISMO. No lo
        // hacian: `published_compat` tira cualquier forma que no sea un objeto,
        // mientras el recuento solo miraba las listas. Un `"published":"%17"` se
        // descartaba EN SILENCIO — el mismo defecto que el aviso existe para
        // cerrar, en la forma que nadie miro.
        //
        // El numero NO se puede saber aqui, y por eso el hecho tiene una variante
        // propia en vez de un `usize`: decir "1" seria inventar una cifra que nadie
        // conto, y un aviso que miente es peor que ningun aviso.
        let dir = probe_root("dropped-scalar");
        let state = StateDir::at(&*dir);
        let _ = std::fs::create_dir_all(state.file("x").parent().expect("tiene padre"));

        for raw in [
            r#"{"lane_names":["Ñ","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                "continuous":["%17"],"published":"%17"}"#,
            r#"{"lane_names":["Ñ","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                "continuous":["%17"],"published":3}"#,
            r#"{"lane_names":["Ñ","","","","","","","",""],
                "lane_order":[0,1,2,3,4,5,6,7,8],"prompts":[],"pane_lane":{},"notes":{},
                "continuous":["%17"],"published":null}"#,
        ] {
            std::fs::write(state.file("board.json"), raw)
                .expect("el test necesita escribir su board");
            let st = Store::load(&state);
            assert_eq!(
                st.dropped_published,
                Dropped::Unknown,
                "esta forma tambien se tira, asi que tambien se dice: {}",
                raw
            );
            assert!(
                st.published_stories().is_empty(),
                "y se tira de verdad: {}",
                raw
            );
            // La sonda de que el board del test PARSEA: sin esto, un JSON mal
            // escrito daria "todo vacio" y el assert de arriba pasaria sin medir.
            assert_eq!(st.lane_names[0], "Ñ", "el board del test tiene que PARSEAR");
            assert!(st.is_continuous("%17"), "y el resto sobrevive: {}", raw);
        }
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
    fn republishing_takes_the_merge_mark_with_the_rest() {
        // LA MARCA DEL MERGE ES DEL PULL REQUEST ANTERIOR, y republicar abre uno
        // NUEVO. Dejarla puesta haria dos cosas malas a la vez: pintar `⇧ merged`
        // sobre un PR recien abierto, y —peor— hacer que `m` sobre esa story se
        // creyera ya hecha, o sea DESARMAR el merge del PR nuevo para siempre.
        //
        // Se ejercita por `set_published`, que es el camino de produccion que llama
        // a `clear_reviews`: atar solo la funcion auxiliar no ata su uso.
        let mut s = Store::default();
        s.set_published("RM-9", "/wt/rm-9", "feat/rm-9", None);
        s.set_last_review("RM-9", "r1");
        s.set_approved("RM-9");
        assert!(s.set_merged("RM-9"), "la primera marca es nueva");
        // Otra story, para comprobar que solo se toca la suya.
        s.set_published("VT-3", "/wt/vt-3", "feat/vt-3", None);
        assert!(s.set_merged("VT-3"));

        // REPUBLICAR: el hecho que hace que la marca deje de ser cierta.
        s.set_published("RM-9", "/wt/rm-9", "feat/rm-9", None);
        assert!(
            !s.is_merged("RM-9"),
            "la marca del merge habla del PR anterior: {:?}",
            s.merged
        );
        assert!(s.is_merged("VT-3"), "la vecina no se toca: {:?}", s.merged);
        // Y las demas marcas se fueron con ella, que es lo que `clear_reviews`
        // garantiza como una sola cosa.
        assert_eq!(s.last_review("RM-9"), None);
        assert!(!s.is_approved("RM-9"));
    }

    #[test]
    fn marking_a_merge_twice_says_the_second_time_that_it_was_not_new() {
        // ES EL GUARDA DE LA IDEMPOTENCIA, no un detalle de aviso: quien llama lo
        // mira ANTES de invocar `pr merge`, asi que un `set_merged` que devolviera
        // siempre `true` dejaria pasar un SEGUNDO merge sobre el mismo Pull
        // Request — la unica operacion del proyecto que no se deshace.
        let mut s = Store::default();
        assert!(s.set_merged("RM-9"), "la primera vez es nueva");
        assert!(!s.set_merged("RM-9"), "la segunda YA NO, y por eso corta");
        assert_eq!(s.merged.len(), 1, "sin duplicar: {:?}", s.merged);
        // Y la sonda por el otro lado: otra story SI es nueva. Sin ella, un
        // `set_merged` que devolviera siempre `false` pasaria la asercion de
        // arriba y no se podria mergear nada nunca.
        assert!(s.set_merged("VT-3"), "otra story si es nueva");
        assert!(s.is_merged("RM-9") && s.is_merged("VT-3"));
    }

    #[test]
    fn the_merge_mark_survives_a_round_trip_to_disk() {
        // Un estado que decide si una operacion IRREVERSIBLE se vuelve a disparar
        // TIENE que llegar al disco: sin esto, reabrir ckan dejaria la story a un
        // `m` de un segundo merge.
        let scratch = crate::testtmp::Scratch::new("store-merged");
        let state = StateDir::at(scratch.path());
        let mut s = Store::default();
        s.set_merged("RM-9");
        s.save_without_pruning(&state);
        let back = Store::load(&state);
        assert!(
            back.is_merged("RM-9"),
            "la marca del merge tiene que sobrevivir al reinicio: {:?}",
            back.merged
        );
        // Y NO se poda contra los panes: va por clave de story, y el pane de una
        // story mergeada esta cerrado casi por definicion. Podarla ahi borraria
        // justo el caso que existe para cubrir.
        let mut s = back;
        s.save(&state, &[]);
        assert!(
            Store::load(&state).is_merged("RM-9"),
            "una lista de panes no dice nada de una marca por clave de story"
        );
    }

    #[test]
    fn a_board_written_before_the_reviews_existed_still_loads() {
        // El fichero del usuario NO tiene los campos nuevos. Sin `serde(default)`
        // la deserializacion fallaria entera y `Store::load` degradaria a un board
        // por defecto: el usuario perderia sus lanes, sus notas y sus prompts al
        // actualizar ckan.
        let scratch = crate::testtmp::Scratch::new("store-old");
        let dir = scratch.path();
        let state = StateDir::at(dir);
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
        // El cursor del reparto tampoco estaba: arranca por el principio, que es
        // exactamente lo que hacia antes de persistirse.
        assert_eq!(s.review_cursor, 0);
    }

    #[test]
    fn both_review_cursors_survive_the_disk_in_both_directions() {
        // UN FORMATO TIENE DOS DIRECCIONES, y el cursor del reparto es un campo
        // NUEVO: hay que medir las dos, porque un board escrito por esta version lo
        // puede leer una anterior.
        let scratch = crate::testtmp::Scratch::new("store-cursor");
        let dir = scratch.path();
        let state = StateDir::at(dir);

        // DIRECCION 1: lo que se escribe se vuelve a leer. Sin esto, el arreglo de
        // la inanicion entre arranques no existiria — el cursor volveria a cero en
        // cada uno.
        let mut s = Store::default();
        s.lane_names[0] = "ONE".into();
        s.review_cursor = 5;
        // LOS DOS CURSORES, y con valores DISTINTOS: son dos colas de longitudes
        // distintas y comparten codigo de reparto, asi que dos campos que
        // guardaran lo mismo se leerian igual de bien aunque uno pisara al otro.
        // Con valores distintos, cruzarlos se ve.
        s.approved_cursor = 3;
        s.save_without_pruning(&state);
        let back = Store::load(&state);
        assert_eq!(back.review_cursor, 5, "el cursor no volvio del disco");
        assert_eq!(
            back.approved_cursor, 3,
            "el cursor del segundo plano no volvio del disco"
        );

        // DIRECCION 2: UNA VERSION VIEJA LEYENDO UN BOARD NUEVO. Se simula con la
        // forma que el board tenia ANTES —sin el campo— comprobando que lo que la
        // version vieja SI conoce sigue intacto: serde ignora los campos que no
        // conoce, asi que lo unico que una version anterior se pierde es el punto
        // de partida del reparto, no un dato del usuario.
        let raw = std::fs::read_to_string(state.file("board.json"))
            .expect("el board recien guardado tiene que existir");
        assert!(
            raw.contains("review_cursor"),
            "el campo tiene que llegar al fichero: {}",
            raw
        );
        assert!(
            raw.contains("approved_cursor"),
            "el cursor del segundo plano tiene que llegar al fichero: {}",
            raw
        );
        // El board SIN el campo —lo que escribiria una version vieja— lo lee esta
        // sin perder nada mas.
        // El board se guarda con sangrado, asi que se quita LA LINEA del campo. Y
        // la coma de la anterior con ella: `review_cursor` es el ultimo campo, o
        // sea que dejarla daria un JSON invalido y el test mediria un fallo de
        // parseo en vez de la compatibilidad.
        let stripped = {
            let kept: Vec<&str> = raw
                .lines()
                .filter(|l| !l.contains("review_cursor") && !l.contains("approved_cursor"))
                .collect();
            let mut out = kept.join("\n");
            if let Some(i) = out.rfind(',') {
                if out[i + 1..].trim_start().starts_with('}') {
                    out.remove(i);
                }
            }
            out
        };
        assert!(
            !stripped.contains("review_cursor") && !stripped.contains("approved_cursor"),
            "la sonda no quito los campos: {}",
            stripped
        );
        std::fs::write(state.file("board.json"), &stripped)
            .expect("el test necesita escribir su board");
        let old = Store::load(&state);
        assert_eq!(old.lane_names[0], "ONE", "el resto del board tiene que sobrevivir");
        assert_eq!(old.review_cursor, 0, "sin el campo, se arranca por el principio");
        assert_eq!(
            old.approved_cursor, 0,
            "sin el campo, el segundo plano arranca por el principio"
        );
    }
}

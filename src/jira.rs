//! Cliente de la API REST de Jira Cloud.
//!
//! FRONTERA: este es el UNICO modulo que hace HTTP, igual que `tmux.rs` es el
//! unico que invoca tmux. Nadie mas construye peticiones ni interpreta codigos
//! de estado.
//!
//! Complementaria a esa regla: `jira.rs` NUNCA lee de disco. Las credenciales
//! llegan siempre como parametro desde `config.rs`. Asi el cliente se puede
//! ejercitar con credenciales de prueba sin tocar el fichero del usuario, y no
//! hay dos sitios que sepan donde vive la configuracion.
//!
//! Lo que expone son metodos de DOMINIO (`list_stories`), no un `get(path)`
//! generico: si la forma de la API se filtrase a los llamantes, cambiar de
//! endpoint obligaria a tocarlos a todos.
//!
//! DEJO DE SER SOLO LECTURA en T10: `transition_to_first_of` hace un POST que MUEVE una
//! story en el Jira real del usuario. Es la primera escritura de la aplicacion,
//! y eso cambia el peor fallo posible: antes era mostrar algo mal, ahora es
//! dejar el tablero del usuario tocado y que tenga que arreglarlo a mano. De
//! ahi dos reglas que valen solo para la escritura:
//!
//! - NINGUNA ruta ejecuta una transicion sin que se pida explicitamente. No hay
//!   transiciones al refrescar, al navegar ni al arrancar, y la TUI no expone
//!   ninguna tecla que mueva tarjetas.
//! - El POST NO se reintenta. Ver `transition_to_first_of`.

use crate::config::{JiraConfig, Secret};
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// SUPUESTO FRAGIL: la version de la API de Jira Cloud va incrustada en la
/// ruta. Atlassian ya ha roto compatibilidad entre la 2 y la 3 (el campo
/// `description` paso de texto plano a un documento ADF), asi que esto no es
/// un detalle cosmetico: el dia que haya una v4, este es el unico sitio que
/// tocar. Mismo criterio que los patrones de titulo de pane en `tmux.rs`.
const API_BASE: &str = "/rest/api/3";

/// Endpoint de busqueda por JQL. En la v3 el antiguo `/search` quedo obsoleto
/// en favor de `/search/jql`, que pagina por token en vez de por offset.
const SEARCH_PATH: &str = "/search/jql";

/// Endpoint de identidad ("quien soy con estas credenciales").
///
/// SUPUESTO FRAGIL, y el motivo de que exista `verify_credentials`: MEDIDO
/// contra el Jira real, `/search/jql` con un token invalido NO responde 401,
/// responde 200 con `{"issues":[],"isLast":true}`. Es decir, unas credenciales
/// rotas son indistinguibles de un proyecto vacio si solo se mira la busqueda.
/// `/myself` si devuelve 401 limpio, asi que la autenticacion se comprueba
/// aqui y no se deduce del resultado de una busqueda.
const MYSELF_PATH: &str = "/myself";

/// Endpoint de busqueda de proyectos.
///
/// SUPUESTO FRAGIL, y el motivo de que exista `resolve_project`: MEDIDO contra
/// el Jira real, `/search/jql` con una clave de proyecto inexistente NO
/// responde 404 ni 400, responde 200 con `{"issues":[],"isLast":true}` (lo
/// mismo que devuelve un proyecto vacio de verdad). Es el mismo problema que
/// con las credenciales: "sin resultados" de Jira nunca significa "sin
/// resultados". Por eso la existencia del proyecto se comprueba aqui y no se
/// deduce de la busqueda.
///
/// Se usa `/project/search` y no `/project/{key}`, que seria lo obvio, porque
/// `/project/{key}` SOLO acepta la clave (`RM`) y devuelve 404 para el nombre
/// (`revolucionmusic`). El config.toml del usuario mapea nombres, que JQL si
/// resuelve; con `/project/{key}` una configuracion que hoy funciona pasaria a
/// fallar. `/project/search` acepta ambos, igual que JQL.
const PROJECT_SEARCH_PATH: &str = "/project/search";

/// Endpoint de transiciones de un issue, GET y POST sobre la MISMA ruta.
///
/// SUPUESTO FRAGIL, y el que mas cuesta si se olvida: mover una story NO es
/// escribir el campo `status`. Es un protocolo de dos pasos: el GET dice que
/// transiciones ofrece Jira DESDE EL ESTADO ACTUAL, y el POST ejecuta una de
/// ellas por `id`.
///
/// Consecuencia que obliga a resolver el id en cada llamada: los `id` NO son
/// estables entre proyectos ni entre workflows, asi que no se pueden cachear ni
/// escribir a mano. Y la lista depende del estado actual: la misma story ofrece
/// transiciones distintas segun donde este.
const TRANSITIONS_PATH: &str = "/transitions";

/// Prefijo del endpoint de un issue concreto (`/issue/{key}`).
const ISSUE_PATH: &str = "/issue";

/// Prefijo de la pagina WEB de un issue (`/browse/{key}`), la que abre una
/// persona en el navegador.
///
/// No cuelga de `API_BASE`: no es un endpoint de la API sino la url que se le
/// ensena a alguien, y por eso la unica que se pone en el cuerpo de un Pull
/// Request. Mandar ahi la de la API abriria un JSON.
const BROWSE_PATH: &str = "/browse";

/// Sufijo del endpoint de comentarios de un issue (`/issue/{key}/comment`).
///
/// Solo se usa para ESCRIBIR. Leer los comentarios de una tarjeta es el mismo
/// endpoint por GET, pero eso no se hace aqui: quien lea tendra ademas que
/// decidir cuales van dirigidos a ckan y recordar cuales ya consumio, y nada de
/// eso existe todavia.
const COMMENT_PATH: &str = "/comment";

/// Marca con la que ckan firma los comentarios que escribe.
///
/// No es decoracion: quien lea comentarios mas adelante tendra que separar los
/// suyos de los que escribe el equipo, y sin una marca puesta desde el primer
/// comentario habria que tratar dos formatos — los de antes de la marca y los de
/// despues. Ponerla ya sale gratis.
///
/// Y ESE MOMENTO LLEGO: `orchestrator` la usa para dejar fuera del contexto de la
/// sesion los comentarios que escribio ckan. Sin filtrarlos, la sesion leeria sus
/// propios hitos —"blocked: ...", "pull request abierto"— como si fueran
/// instrucciones del equipo. Publica para que el filtro compare contra ESTA
/// constante y no contra una copia que se quedaria vieja.
pub const COMMENT_PREFIX: &str = "ckan · ";

/// Lo que se dice cuando un POST de comentario contesta 2xx con un cuerpo que ni
/// siquiera es JSON.
///
/// SUPUESTO FRAGIL aislado aqui: no es que la API haya cambiado, es que quien
/// contesta NO es la API. MEDIDO en esta instalacion: con el token caducado,
/// Atlassian devuelve 200 y el HTML del formulario de login. El texto manda a
/// mirar las credenciales y no la red, porque es lo que de verdad hay que
/// arreglar, y es corto a proposito: viaja hasta la barra de estado, que no hace
/// wrap.
const NOT_JSON: &str = "the answer was not JSON, so the comment was NOT written. \
Check that [jira].token is still valid";

/// Lo que se dice cuando el cuerpo si es JSON pero no trae el comentario creado.
///
/// Se separa de `NOT_JSON` porque el arreglo es otro: aqui quien contesta habla
/// JSON, asi que apuntar a las credenciales mandaria a mirar donde no esta.
const NOT_A_COMMENT: &str = "the answer carried no comment, so nothing was written";

/// Lo mismo que `NOT_JSON` pero para el POST de una transicion.
///
/// Se separa en vez de reusar `NOT_JSON` porque el texto tiene que ser VERAZ: lo
/// que no ocurrio aqui es el movimiento de la tarjeta, no un comentario. La
/// causa medida es la misma —un token que caduca ENTRE el GET y el POST, o un
/// proxy que solo rompe las escrituras— y por eso manda al mismo sitio.
const NOT_MOVED: &str = "the answer was not JSON, so the card was NOT moved. \
Check that [jira].token is still valid";

/// Campos que pedimos explicitamente. Sin esto Jira devuelve el issue entero
/// (decenas de campos, incluido el ADF de la descripcion): kilobytes por story
/// que ni deserializamos.
///
/// `attachment` entra en la MISMA peticion que ya se hacia y no cuesta ninguna
/// llamada extra. Es lo que permite que la confirmacion del arranque diga
/// cuantas imagenes trae la story sin tocar la red al pulsar `s`: el dato ya
/// esta cargado. La contrapartida aceptada es que el recuento puede quedarse
/// viejo si alguien adjunta algo despues del ultimo refresco; para eso esta `r`.
/// `description` entra por la misma puerta y con el mismo argumento: viaja en la
/// peticion que ya se hacia. La contrapartida es que vuelve a traer el ADF que
/// el comentario de arriba se felicitaba por no traer, y es un coste aceptado a
/// sabiendas: sin el texto, la sesion ve las capturas de la story y no lo que
/// las explica. `MAX_DESCRIPTION_BYTES` acota lo que de ahi acaba en disco.
/// `comment` entra por la misma puerta que los otros dos y con el mismo
/// argumento: viaja en la peticion que ya se hacia, sin llamadas extra. Lo pidio
/// el usuario —*"los comentarios de jira todos"*— y la razon es que en sus
/// tickets la discusion vive ahi: la descripcion dice el que, y los comentarios
/// las decisiones que se tomaron despues. Una sesion que solo lee la descripcion
/// repite trabajo ya descartado en la conversacion.
///
/// TODOS y no los ultimos N, que es lo que se pidio explicitamente. Lo que acota
/// el tamano es `MAX_COMMENTS_BYTES` sobre el texto ya aplanado, no un recuento:
/// asi una conversacion larga de mensajes cortos cabe entera, que es el caso
/// normal, y lo que se frena es el volcado patologico.
const SEARCH_FIELDS: &str = "summary,status,attachment,description,comment";

/// Tipos de issue que NO son trabajo y no entran en el tablero.
///
/// Una epica es un CONTENEDOR: agrupa el trabajo de otros issues y no se
/// desarrolla por si misma, asi que arrancarla abriria un worktree y una sesion
/// de Claude para algo que no tiene codigo que escribir. Lo pidio el usuario
/// despues de verlas en el tablero.
///
/// `Subtask` va con ella por lo mismo y no es un extra: cuelga de un issue padre
/// que YA esta en el tablero, asi que pintarla duplicaria el mismo trabajo en dos
/// tarjetas — y dos sesiones sobre el mismo worktree es exactamente lo que este
/// proyecto evita en todas partes.
///
/// Se filtra EN EL JQL y no al pintar: lo que no se pide no viaja, no se
/// deserializa y no se pagina. Un filtro en la vista traeria las epicas enteras
/// —con su descripcion en ADF y sus comentarios— para tirarlas despues.
///
/// Los nombres son los MEDIDOS en esta instancia (`jira.sh types IK`). Un
/// proyecto que no tenga alguno de los dos no falla: `NOT IN` sobre un tipo que
/// no existe simplemente no descarta nada.
const CONTAINER_TYPES: &[&str] = &["Epic", "Subtask"];

/// Tope de lo que se escribe de una descripcion, en BYTES.
///
/// SUPUESTO FRAGIL aislado aqui: es un tope de sentido comun, no un limite de
/// Jira. 32 KB de texto son unas 500 lineas, asi que cualquier descripcion real
/// cabe entera; lo que frena es la patologica, un volcado de logs pegado en el
/// campo. No se copia el tope de las imagenes (10 MB) porque una imagen es
/// binaria y esto es texto que alguien tiene que leer.
///
/// Al superarse SE DICE, igual que con los adjuntos descartados: ver
/// `flatten_adf`.
pub const MAX_DESCRIPTION_BYTES: usize = 32 * 1024;

/// Lo que se anade al final de una descripcion recortada.
///
/// Va DENTRO del texto y no solo en el mensaje de estado porque el fichero se
/// lee sin el mensaje delante: quien abra `.ckan/story.md` a mitad de una sesion
/// tiene que ver ahi mismo que aquello no acaba, y no creer que la story decia
/// justo eso.
const TRUNCATED_MARK: &str = "\n\n[truncated: the description is longer than 32 KB]";

/// Cuantos issues por pagina. El maximo que acepta Jira es 100; pedimos eso
/// para gastar el minimo de peticiones en proyectos con muchas stories.
const PAGE_SIZE: &str = "100";

/// Tope de paginas por proyecto. Cortafuegos contra un bucle infinito si Jira
/// devolviese siempre un token de continuacion: preferimos una lista truncada
/// a un proceso colgado pidiendo paginas para siempre.
const MAX_PAGES: usize = 50;

/// Timeouts explicitos. Sin esto `ureq` espera indefinidamente y un Jira que
/// no responde congela el hilo que llama. Son generosos para una red lenta
/// pero finitos: siempre se acaba devolviendo un error accionable.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Tope de tiempo del camino que corre DENTRO del ciclo de reviews, mas corto
/// que el general y por el mismo motivo que `github::GH_REVIEWS_TIMEOUT`.
///
/// # El defecto: un tope en serie que nadie sumo
///
/// Los de arriba son los de una accion que el usuario PIDIO —arrancar una story,
/// bloquearla— y ahi esperar es correcto: hay alguien delante mirando, y cortar
/// pronto una escritura que quiza se aplico es peor que tardar. El ciclo de
/// reviews es lo contrario: corre SOLO cada `app::REVIEW_POLL` (60 s), sin que
/// el usuario haya pedido nada, y su coste se multiplica por las stories
/// publicadas.
///
/// Y por ese camino se escribe en Jira: cuando el revisor pide cambios,
/// `orchestrator::apply_changes_requested` comenta y mueve la tarjeta, o sea TRES
/// peticiones (el POST del comentario, el GET que resuelve el destino y su POST)
/// DENTRO del bucle presupuestado. Con los topes generales, UNA sola
/// story contra un Jira que acepta la conexion y no contesta se comia el periodo
/// entero: MEDIDO, 60,46 s con `REVIEW_BUDGET` de 45 s y `REVIEW_POLL` de 60 s,
/// UNA lectura de `gh` en todo el ciclo. El presupuesto de 45 s no cortaba nada
/// porque se mira ANTES de empezar cada story y la primera ya se lo habia
/// gastado todo. Ver `the_review_cycle_never_runs_longer_than_its_own_period`.
///
/// # Por que 3 s
///
/// Porque el margen del ciclo es `REVIEW_POLL - REVIEW_BUDGET` = 15 s, y ahi
/// tiene que caber el PEOR CASO DE UNA story entera: 1 s de `worktree::is_usable`
/// mas 8 s de `github::GH_REVIEWS_TIMEOUT` mas lo que cueste Jira. O sea que a
/// Jira le quedan 6 s, y ESE es el numero que `POLL_WRITE_BUDGET` tiene que
/// respetar de verdad — no el que sea comodo escribir.
///
/// 3 s y no menos por lo mismo que los 8 s de `gh`: Jira Cloud contesta en
/// cientos de milisegundos y una red lenta puede tardar segundos de verdad. Lo
/// que se corta es el cuelgue, no la espera legitima. Y cortarla no pierde nada
/// que no se recupere: la marca local ya esta escrita —lo local va primero— y lo
/// que falla se DICE, con su motivo, en el aviso de la barra.
///
/// # "El cuelgue, no la espera legitima" es una afirmacion MEDIBLE, y estuvo MAL
///
/// Estos 3 s son de PETICION, pero el camino comparte ademas un deadline de
/// CONJUNTO (`POLL_WRITE_DEADLINE`, tambien 3 s), asi que lo que cada peticion
/// puede tardar sin que el camino se rompa NO es 3 s: es el deadline repartido
/// entre las peticiones que el camino haga. Con un GET de transiciones por cada
/// nombre de `orchestrator::DEV_STATES` eran CINCO, y el umbral caia a ~750 ms —o
/// sea que a 800 ms, que son "cientos de milisegundos", ya se cortaba una espera
/// legitima y el comentario no llegaba a escribirse. La frase de arriba era falsa
/// en el caso que describe.
///
/// La raiz eran las peticiones que sobraban, no el tope. Los tres nombres se
/// buscan ahora en la lista de UNA lectura (`transition_to_first_of`), asi que el
/// camino son TRES peticiones y el umbral MEDIDO —barrido de latencia con un Jira
/// que contesta 200 correcto pero tarda— sube de ~750 ms a ~1,5 s sin tocar
/// ningun tope:
///
///   por peticion   con 5 peticiones          con 3 peticiones
///     740 ms       movida y comentada        movida y comentada
///     750 ms       movida, SIN comentario    movida y comentada
///    1000 ms       ni movida ni comentada    movida y comentada
///    1480 ms       ni movida ni comentada    movida y comentada
///    1500 ms       ni movida ni comentada    COMENTADA, sin mover
///
/// Lo ata `app::a_slow_but_healthy_jira_still_gets_the_card_moved_and_commented`,
/// que ademas fija el numero de peticiones con un `assert_eq!` — el umbral se
/// DERIVA de ese numero, asi que dejarlo suelto lo dejaria caer otra vez.
const POLL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// Lo que el deadline del camino deja EMPEZAR peticiones nuevas.
///
/// NO es lo que el camino cuesta: se mira ANTES de cada peticion, asi que la
/// ultima que entra puede empezar un instante antes de vencer y pagar su tope
/// entero. La cota real es esto MAS `POLL_READ_TIMEOUT`, y es la que se publica
/// en `POLL_WRITE_BUDGET` — un tope que se comprueba antes de un paso acota en
/// `tope + un paso`, que es exactamente la clase de defecto que este arreglo
/// viene a cerrar. Escribir aqui el numero bonito y sumar el otro seria repetirla.
const POLL_WRITE_DEADLINE: Duration = Duration::from_secs(3);

/// LO QUE EL CAMINO DE JIRA DEL CICLO DE REVIEWS CUESTA COMO MUCHO, POR STORY,
/// sumando TODAS sus peticiones. Es la cota REAL, la que hay que sumar contra el
/// periodo del ciclo.
///
/// Un tope POR PETICION no acota un camino de varias: `apply_changes_requested`
/// hace TRES —el POST del comentario, el GET que resuelve el destino y su POST,
/// CONTADAS instrumentando el servidor en
/// `app::a_slow_but_healthy_jira_still_gets_the_card_moved_and_commented`—, y
/// multiplicarlas por `POLL_READ_TIMEOUT` se sale del margen del ciclo. Lo que se
/// acota es el CONJUNTO, con un deadline
/// (`POLL_WRITE_DEADLINE`) que se mira antes de cada peticion: la primera que lo
/// encuentre vencido falla sin salir a la red, y el resto del camino se entera
/// por el error tipado como de cualquier otro fallo de escritura.
///
/// Y el numero IMPORTA, no es color: el deadline repartido entre N peticiones
/// acota cada una en `deadline/(N-1)` —la primera arranca antes de que corra el
/// reloj—, asi que cuantas mas haga el camino, antes convierte un Jira LENTO en
/// uno roto. Eran CINCO (un GET de transiciones por cada nombre de
/// `orchestrator::DEV_STATES`) y el umbral estaba en ~750 ms; con TRES esta en
/// ~1,5 s. Ver el barrido de latencia en `POLL_CONNECT_TIMEOUT`.
///
/// # Por que es una SUMA y no el deadline a secas
///
/// Porque el deadline se comprueba ANTES de cada peticion y no corta la que ya
/// esta en vuelo: la ultima que entra puede arrancar un instante antes de vencer
/// y pagar `POLL_READ_TIMEOUT` entero. O sea que la cota es `deadline + un tope`,
/// no el deadline. MEDIDO con los topes reales y un Jira que acepta y no
/// contesta: UNA story tardo 6,09 s — un deadline de 3 s mas una lectura de 3 s.
/// Escribir 5 s aqui porque suena redondo, con 6 medidos, seria declarar una cota
/// que el producto no cumple, que es el defecto que este arreglo cierra.
///
/// Se deriva de sus dos operandos en vez de escribirse a mano por lo mismo: si
/// alguien sube uno, esto sube solo y `app` lo suma bien. Lo que NO se puede
/// derivar —el reparto de `app::QUOTA_SHARE_DIVISOR`— queda atado por su test.
///
/// # La suma, contra el periodo
///
/// El presupuesto del ciclo se comprueba ANTES de empezar cada story, asi que la
/// cota real del ciclo es `REVIEW_BUDGET` + el peor caso de UNA story:
///
///   45 s + (1 s de `is_usable` + 8 s de `gh` + 6 s de Jira) = 60 s  <=  60 s
///
/// que es lo que `app::the_cycle_budget_fits_inside_the_polling_period` comprueba,
/// y lo que `app::QUOTA_SHARE_DIVISOR` divide para repartir el turno del segundo
/// plano. Va JUSTO, sin margen: un segundo mas en cualquiera de los cuatro y el
/// ciclo se solapa consigo mismo. Por eso los cuatro estan atados por ese test.
///
/// Se cuenta desde que arranca el camino de Jira de ESA story y no desde el
/// principio del ciclo: lo que acota es el coste de una story, que es la unidad
/// que el presupuesto del bucle no puede partir.
///
/// # Por que solo tests
///
/// Porque produccion no la usa para decidir nada —quien corta es el deadline— y
/// quien la necesita es `app.rs`, para SUMARLA contra el periodo del ciclo. Es la
/// misma costura que `github::reviews_timeout` y por lo mismo: cruzar la frontera
/// del modulo por una suma es peor que exponerle el numero a quien tiene que
/// sumarlo.
#[cfg(test)]
pub const POLL_WRITE_BUDGET: Duration =
    Duration::from_secs(POLL_WRITE_DEADLINE.as_secs() + POLL_READ_TIMEOUT.as_secs());

/// El deadline de produccion para el camino del ciclo de reviews. Lo expone
/// `jira.rs` porque el numero es suyo: `app.rs` lo pasa a `JiraClient::within` y
/// solo lo baja en tests.
pub fn poll_write_deadline() -> Duration {
    POLL_WRITE_DEADLINE
}

/// Lo que cuesta la peticion EN VUELO cuando el deadline vence. Solo tests, por
/// lo mismo que `POLL_WRITE_BUDGET`: un test que baja el deadline no puede bajar
/// esto —vive en el agente de `ureq`— y necesita sumarlo para escribir su techo
/// con la MISMA aritmetica que la cota real, en vez de una holgura a ojo.
#[cfg(test)]
pub fn poll_read_timeout() -> Duration {
    POLL_READ_TIMEOUT
}

/// El sufijo por el que se RECONOCE en el cable una peticion de comentario.
///
/// Solo tests, y se expone en vez de copiarlo porque un test que quiera saber que
/// llego primero tiene que clasificar la peticion por la MISMA cadena con la que
/// se construye la url: con un literal copiado, renombrar el endpoint dejaria el
/// test verde clasificando todo como "lo otro". Ver
/// `orchestrator::the_comment_is_sent_before_the_transition`.
#[cfg(test)]
pub fn comment_path() -> &'static str {
    COMMENT_PATH
}

/// Lo mismo para las transiciones, y por lo mismo. GET y POST comparten ruta:
/// quien clasifique tendra que mirar tambien el METODO si le importa cual es.
#[cfg(test)]
pub fn transitions_path() -> &'static str {
    TRANSITIONS_PATH
}

/// Una story tal y como la usamos. Deliberadamente plana y minima.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Story {
    /// La clave visible (`RM-42`). Es lo que identifica al issue de cara al
    /// usuario y en las URLs.
    pub key: String,
    pub summary: String,
    /// Nombre del estado ("To Do", "In Progress"). Texto libre configurable
    /// por proyecto: es lo que se muestra, y tambien por lo que se agrupa en
    /// columnas (ver `jira_board.rs`).
    pub status: String,
    /// Categoria del estado segun Jira (`new` / `indeterminate` / `done`).
    ///
    /// Se usa para UNA sola cosa: saber si el estado es terminal, porque el
    /// nombre "Done" es configurable y cada proyecto puede llamarlo distinto.
    /// NO se usa para repartir en columnas: MEDIDO contra los proyectos
    /// reales, `Blocked`, `In Review` y `To Do` comparten categoria `new`, que
    /// es justo lo que el tablero necesita distinguir, y ademas la categoria de
    /// un mismo estado cambia entre proyectos (`In Review` es `indeterminate`
    /// en RM y `new` en VT).
    ///
    /// No cuesta una peticion extra: el `fields=summary,status` que ya se pide
    /// trae el objeto `statusCategory` anidado.
    pub status_category: String,
    /// Los ficheros adjuntos, TAL Y COMO los lista Jira: sin filtrar por tipo ni
    /// por tamano. Que cuenta como adjunto util (solo imagenes, con topes) es
    /// decision del arranque y vive en `orchestrator.rs`; aqui solo se trae el
    /// dato, igual que `list_stories` no decide que issue es una story.
    ///
    /// Tampoco cuesta una peticion extra: ver `SEARCH_FIELDS`.
    pub attachments: Vec<Attachment>,
    /// La descripcion YA APLANADA a texto plano, o vacia si la story no tiene.
    ///
    /// Se aplana AQUI y no en el llamante porque lo que llega de Jira es ADF (un
    /// arbol JSON anidado) y ese formato no debe salir de este modulo: si el
    /// `Value` viajara, cualquiera acabaria recorriendolo por su cuenta y habria
    /// dos aplanadores que divergen. Lo que sale es lo que un humano leeria.
    ///
    /// Vacia cubre los DOS casos que no se distinguen ni hacen falta distinguir:
    /// la story sin descripcion (lo normal en Jira, el campo ni viene) y la que
    /// aplana a nada (una tabla vacia, un `rule` suelto). En los dos no hay
    /// texto que ensenar, y quien la usa no escribe fichero.
    ///
    /// Tampoco cuesta una peticion extra: ver `SEARCH_FIELDS`.
    pub description: String,
    /// Si la descripcion se recorto por pasar de `MAX_DESCRIPTION_BYTES`.
    ///
    /// Va aparte y no se deduce de la longitud del texto: la marca de recorte
    /// ocupa, asi que comparar el tamano final contra el tope daria falsos
    /// negativos. Un recorte se dice, como cualquier descarte.
    pub description_truncated: bool,
    /// LA CONVERSACION de la tarjeta, en el orden en que Jira la devuelve (del
    /// mas antiguo al mas nuevo), con el cuerpo YA APLANADO.
    ///
    /// TODOS los comentarios, que es lo que el usuario pidio. En sus tickets la
    /// discusion vive aqui: la descripcion dice el QUE y los comentarios las
    /// decisiones tomadas despues. Una sesion que solo lee la descripcion repite
    /// trabajo que la conversacion ya descarto.
    ///
    /// Vacio cubre los dos casos que no hace falta distinguir, igual que en la
    /// descripcion: la story sin comentarios (Jira ni manda el campo) y aquella
    /// cuyos comentarios aplanan a nada.
    ///
    /// Tampoco cuesta una peticion extra: ver `SEARCH_FIELDS`.
    pub comments: Vec<Comment>,
}

/// Un comentario de una story, con lo justo para reconstruir la conversacion.
///
/// Se queda con autor, fecha y cuerpo, y descarta el resto de lo que Jira manda
/// (`id`, `self`, `updateAuthor`, `visibility`, `jsdPublic`): quien lee esto es
/// una sesion de Claude que necesita ENTENDER la discusion, no auditarla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    /// El nombre visible de quien lo escribio, o `(unknown)` si Jira no lo trae.
    pub author: String,
    /// La marca de tiempo TAL Y COMO la manda Jira, sin parsear.
    ///
    /// Sin parsear a proposito: lo unico que se hace con ella es ensenarla, y un
    /// formato que no entendamos se lee mejor crudo que convertido en un error.
    pub created: String,
    /// El texto YA APLANADO desde ADF, por lo mismo que la descripcion: ese
    /// formato no sale de este modulo.
    pub body: String,
    /// Si el cuerpo se recorto por pasar del tope de `flatten_adf`.
    pub truncated: bool,
}

/// Un fichero adjunto a una story, con lo justo para decidir si se baja y donde.
///
/// Solo se deserializa lo que se usa: la respuesta real trae ademas `id`,
/// `author` (un objeto de usuario entero), `created`, `self` y `thumbnail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// El nombre TAL CUAL lo subio quien lo subio. Viene de fuera y puede llevar
    /// `/`, `..`, espacios o unicode: NUNCA se usa como ruta sin sanear.
    pub filename: String,
    /// El tipo que calculo Jira (`image/png`). Es por lo que se filtra, y no por
    /// la extension: la extension la elige quien sube el fichero, el mime lo
    /// calcula el servidor.
    pub mime_type: String,
    /// Tamano en bytes segun Jira. Se usa para descartar ANTES de bajar lo que
    /// supera el tope: comprobarlo despues seria haber gastado ya la descarga.
    pub size: u64,
    /// De donde se baja el binario. Requiere autenticacion (MEDIDO: sin
    /// credenciales responde 403), asi que solo la puede usar este modulo.
    pub content_url: String,
}

impl Attachment {
    /// Si el adjunto es una imagen, segun el mime que calculo Jira.
    ///
    /// Se compara sin distinguir mayusculas porque el mime es
    /// case-insensitive por RFC 2045, y quedarse fuera por un `Image/PNG`
    /// descartaria una imagen buena.
    pub fn is_image(&self) -> bool {
        self.mime_type.to_ascii_lowercase().starts_with("image/")
    }
}

/// Aplana un documento ADF a texto plano legible.
///
/// FUNCION PURA: no toca red ni disco. Es la unica parte de este modulo que se
/// puede ejercitar entera sin un Jira delante, y por eso los tests la cubren a
/// fondo.
///
/// Opera sobre `serde_json::Value` generico y NO sobre structs por tipo de nodo.
/// ADF crece: Atlassian anade tipos (paneles, expands, tablas, tarjetas) sin
/// avisar, y unos structs cerrados envejecerian con cada uno.
///
/// # La regla que hace que esto funcione
///
/// ANTE UN NODO DESCONOCIDO SE RECORREN SUS HIJOS IGUALMENTE. Es el nucleo del
/// diseno, no una tolerancia: una `table` que no sabemos formatear SIGUE
/// LLEVANDO NODOS `text` DENTRO, y las tablas son un formato corriente en las
/// descripciones de Jira. Ignorar lo desconocido perderia media descripcion sin
/// que nada lo delatara.
///
/// # Los nodos sin texto pero con significado se MARCAN
///
/// Una imagen incrustada, una mencion o un enlace no llevan `text`, pero ahi
/// habia algo. Dejar un hueco silencioso le haria creer a la sesion que en ese
/// punto la descripcion no decia nada, que es peor que una marca fea:
/// `media` -> `[image]`, `mention` -> su `attrs.text`, `emoji` -> su
/// `attrs.shortName`, `inlineCard` -> su `attrs.url`.
///
/// Sin `unwrap()`: todo el recorrido va por `.get()`/`.as_str()` y degrada a
/// vacio. Un ADF con la forma cambiada da menos texto, nunca un panico.
///
/// Devuelve el texto ya normalizado y si hubo que recortarlo.
pub fn flatten_adf(doc: &serde_json::Value) -> (String, bool) {
    let mut sink = Sink::default();
    walk_adf(doc, &mut sink);
    let text = normalize_text(&sink.finish());

    if text.len() <= MAX_DESCRIPTION_BYTES {
        return (text, false);
    }
    // Recorte en frontera de CARACTER aunque el tope sea en bytes, igual que
    // `truncate_to_bytes` en los nombres de fichero: partir un multibyte daria
    // un fichero que no es UTF-8 valido y que la sesion no podria ni abrir.
    let cut = cut_at_char_boundary(&text, MAX_DESCRIPTION_BYTES);
    (format!("{}{}", cut.trim_end(), TRUNCATED_MARK), true)
}

/// El acumulador del recorrido.
///
/// Es un `String` y ademas la POSICION en la que empezo el ultimo separador que
/// emitio un nodo `rule`. Sin ese dato no se puede decidir bien si sobra:
///
/// Un separador final no separa nada y hay que quitarlo, pero eso NO se puede
/// resolver mirando la cadena ya aplanada. Un `---` al final del texto puede
/// venir de un `rule` o de un parrafo que el usuario escribio literalmente asi
/// (que es como se teclea un separador a mano), y una vez aplanados los dos son
/// la misma cadena. Borrar por sufijo perderia texto del usuario EN SILENCIO,
/// que es justo lo que este aplanador existe para evitar. Por eso la decision se
/// toma aqui, donde todavia se sabe de que nodo salio cada cosa.
#[derive(Default)]
struct Sink {
    text: String,
    /// Donde empieza el ultimo `---` puesto por un `rule`, si nada lo ha
    /// tapado ya. `None` en cuanto se escribe cualquier otra cosa detras.
    trailing_rule: Option<usize>,
    /// Si lo que se esta acumulando es el CONTENIDO DE UN ITEM de lista.
    ///
    /// Solo cambia una cosa: una sublista se pega a su item en la linea
    /// siguiente en vez de abrir bloque. Una lista suelta si separa del parrafo
    /// anterior, pero una sublista separada de su propio item por una linea en
    /// blanco se lee como una lista nueva, y a 80x24 gasta una linea por nivel.
    in_list_item: bool,
}

impl Sink {
    /// Anade texto que NO es un separador: lo que venga detras de una regla la
    /// convierte en una regla que si separa, y deja de ser candidata a caer.
    fn push(&mut self, s: &str) {
        if !s.is_empty() {
            self.trailing_rule = None;
        }
        self.text.push_str(s);
    }

    /// Marca que lo escrito a partir de `at` fue un separador de un `rule`.
    fn mark_rule(&mut self, at: usize) {
        self.trailing_rule = Some(at);
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Si no hay nada escrito salvo espacios. Un `rule` con esto a `true` seria
    /// un separador que no separa nada por delante.
    fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// Donde escribiria el siguiente `push`. Es la marca que necesita `rule`.
    fn mark(&self) -> usize {
        self.text.len()
    }

    fn ends_with(&self, s: &str) -> bool {
        self.text.ends_with(s)
    }

    /// El texto sin el separador final, si el ultimo `---` lo puso un `rule` y
    /// no vino nada detras. Un `---` que escribio el usuario no lleva marca y
    /// sale intacto.
    fn finish(self) -> String {
        match self.trailing_rule {
            Some(at) => self.text[..at].to_string(),
            None => self.text,
        }
    }
}

/// El recorrido en si. Anade a `out` lo que cada nodo aporta.
///
/// Separado de `flatten_adf` para que la normalizacion y el tope se apliquen UNA
/// vez sobre el resultado y no en cada nivel de la recursion.
fn walk_adf(node: &serde_json::Value, out: &mut Sink) {
    // Un array es una lista de nodos hermanos: `content` llega asi.
    if let Some(items) = node.as_array() {
        for item in items {
            walk_adf(item, out);
        }
        return;
    }
    let Some(obj) = node.as_object() else {
        // Ni objeto ni array: una hoja suelta que no es un nodo ADF. No aporta.
        return;
    };
    let kind = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let attr = |name: &str| {
        obj.get("attrs")
            .and_then(|a| a.get(name))
            .and_then(|v| v.as_str())
            .unwrap_or("")
    };

    match kind {
        // --- hojas de texto ---
        "text" => {
            let text = obj.get("text").and_then(|t| t.as_str()).unwrap_or("");
            // Un `text` con marca `link` LLEVA la url, y solo ahi: enlazar el
            // diseno, el log o el PR dentro de una frase es como se escribe una
            // descripcion normal en Jira, y quedarse con el ancla dejaria a la
            // sesion leyendo "ver el diseno en Figma" sin forma de llegar a
            // Figma. Es el mismo dato que `inlineCard` ya conserva, y perderlo
            // aqui seria el descarte silencioso que este aplanador evita.
            //
            // Las demas marcas (`strong`, `em`, `code`) se siguen ignorando A
            // PROPOSITO: solo son estilo, no llevan informacion que se pierda.
            match link_href(obj) {
                // Ancla vacia: la url sola, por el mismo motivo que el href
                // vacio degrada al texto solo. `[](url)` es una etiqueta hueca
                // que no se lee, y aqui la informacion que importa es la url.
                Some(href) if text.is_empty() => out.push(href),
                Some(href) if href == text => out.push(text),
                Some(href) => out.push(&format!("[{}]({})", text, href)),
                None => out.push(text),
            }
            return;
        }
        "hardBreak" => {
            out.push("\n");
            return;
        }
        // --- hojas sin texto pero con significado ---
        // Se marcan para que no queden como un hueco. `media` no lleva el nombre
        // del fichero de forma fiable (`attrs.id` es un uuid), asi que la marca
        // generica es lo unico honesto que se puede decir: ahi habia una imagen.
        "media" => {
            out.push("[image]");
            return;
        }
        "mention" => {
            // `attrs.text` ya viene con la arroba ("@Javier"). Sin el, la
            // mencion es un id opaco que no le dice nada a nadie.
            out.push(attr("text"));
            return;
        }
        "emoji" => {
            // El `shortName` (":tada:") y no el `text`: el segundo puede venir
            // vacio, y un nombre corto se lee igual de bien que el glifo.
            out.push(attr("shortName"));
            return;
        }
        "inlineCard" => {
            // La url es TODO lo que la tarjeta lleva: el titulo lo resuelve el
            // navegador contra el servicio, no viaja en el ADF.
            out.push(attr("url"));
            return;
        }
        "rule" => {
            // Una separacion horizontal no es texto, pero SI es estructura: sin
            // ella dos secciones distintas quedarian pegadas.
            //
            // Solo cuenta cuando SEPARA algo, y por eso no se emite con la
            // salida aun vacia. MEDIDO contra el Jira real: una descripcion de
            // solo estructura (un `rule` y una tabla vacia, que es lo que deja
            // el editor al borrar el contenido y no el formato) aplanaba a
            // "---" y escribia un `.ckan/story.md` de una linea. La sesion abria
            // un fichero que no dice NADA creyendo que ahi estaba el contexto,
            // que es justo lo que el caso vacio existe para evitar.
            //
            // Y si nada viene DETRAS tampoco separa: se marca donde empieza para
            // que `Sink::finish` lo pueda quitar. Se marca en vez de mirar el
            // sufijo del texto final porque solo aqui se sabe que este `---`
            // salio de un `rule` y no de un parrafo del usuario.
            if !out.is_blank() {
                let at = out.mark();
                push_block(out, "---");
                out.mark_rule(at);
            }
            return;
        }
        _ => {}
    }

    // --- nodos con hijos ---
    //
    // El prefijo se calcula ANTES de recorrer, y el bloque se cierra DESPUES.
    // Lo que NO se hace es cortar aqui por tipo desconocido: ver el doc.
    let prefix = match kind {
        "heading" => {
            // El nivel viene en `attrs.level` como numero. Se acota a 1..=6
            // porque mas almohadillas dejan de ser un encabezado en Markdown.
            let level = obj
                .get("attrs")
                .and_then(|a| a.get("level"))
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .clamp(1, 6) as usize;
            format!("{} ", "#".repeat(level))
        }
        "blockquote" => "> ".to_string(),
        _ => String::new(),
    };

    // Las listas se recorren AQUI y no por la recursion generica porque el
    // marcador de cada item depende del PADRE: en una `orderedList` es su
    // numero de orden, un dato que el `listItem` no tiene. Lo demas que cuelgue
    // de una lista (ADF no lo hace hoy, pero manana puede) sigue cayendo en la
    // recursion generica, asi que la regla nuclear no se toca.
    if kind == "bulletList" || kind == "orderedList" {
        let ordered = kind == "orderedList";
        let mut inner = Sink::default();
        let mut n = 0usize;
        if let Some(items) = obj.get("content").and_then(|c| c.as_array()) {
            for item in items {
                let is_item =
                    item.get("type").and_then(|t| t.as_str()) == Some("listItem");
                if !is_item {
                    walk_adf(item, &mut inner);
                    continue;
                }
                n += 1;
                let marker = if ordered {
                    format!("{}. ", n)
                } else {
                    "- ".to_string()
                };
                push_list_item(item, &marker, &mut inner);
            }
        }
        let inner = inner.finish();
        let inner = inner.trim_matches('\n');
        if !inner.is_empty() {
            // Las listas son un bloque que contiene lineas; los items ya se
            // separaron solos. Si la lista es hija de un item, `push_block` la
            // pega a su padre sin hueco: ver `Sink::in_list_item`.
            push_block(out, inner);
        }
        return;
    }

    // El codigo se envuelve en vallas para que se vea que lo es: en un `.md` un
    // bloque sin marcar se confunde con prosa mal escrita.
    if kind == "codeBlock" {
        let mut inner = Sink::default();
        walk_adf(obj.get("content").unwrap_or(&serde_json::Value::Null), &mut inner);
        // El lenguaje, si Jira lo trae, para que el resaltado del `.md` valga.
        let inner = inner.finish();
        push_block(out, &format!("```{}\n{}\n```", attr("language"), inner.trim_end()));
        return;
    }

    let mut inner = Sink::default();
    walk_adf(obj.get("content").unwrap_or(&serde_json::Value::Null), &mut inner);
    let inner = inner.finish();
    let inner = inner.trim_matches('\n');
    if inner.is_empty() {
        // Un nodo que no aporto texto no aporta tampoco su prefijo: un "- "
        // suelto o una almohadilla vacia serian ruido que aparenta contenido.
        return;
    }

    match kind {
        // Los que son un BLOQUE: van separados del anterior y del siguiente.
        "paragraph" | "heading" | "blockquote" | "panel" => {
            push_block(out, &format!("{}{}", prefix, inner));
        }
        // TODO LO DEMAS, conocido o no (`doc`, `table`, `mediaSingle`,
        // `expand`, y lo que Atlassian invente manana): se aporta lo que sus
        // hijos dieron, sin formato propio. Es la regla del doc: perder el
        // formato de una tabla es un mal menor; perder su texto no.
        _ => out.push(inner),
    }
}

/// Cuantos espacios se sangra cada nivel de lista anidada.
///
/// Dos y no cuatro: es lo que Markdown pide como minimo para que la sublista
/// cuelgue de su padre, y a 80 columnas cada nivel que se gasta en sangria es
/// texto que se envuelve.
const LIST_INDENT: &str = "  ";

/// Vuelca un `listItem` en `out` con su marcador delante.
///
/// La primera linea lleva el marcador ("- " o "3. ") y TODAS las demas se
/// sangran: un item puede contener varios parrafos y una sublista entera, y sin
/// sangrar lo que viene detras el hijo sale al mismo nivel que el padre y la
/// jerarquia que el usuario escribio se pierde. El texto no se toca, solo se
/// desplaza: esto es fidelidad, no contenido.
fn push_list_item(item: &serde_json::Value, marker: &str, out: &mut Sink) {
    let mut inner = Sink {
        in_list_item: true,
        ..Sink::default()
    };
    walk_adf(item.get("content").unwrap_or(&serde_json::Value::Null), &mut inner);
    let inner = inner.finish();
    let inner = inner.trim_matches('\n');
    if inner.is_empty() {
        // Un item que no aporto texto no aporta tampoco su marcador: un "- "
        // suelto seria ruido que aparenta contenido.
        return;
    }

    // Un item ocupa sus LINEAS, no un bloque: separar los items con una linea
    // en blanco convertiria toda lista en una sucesion de listas de uno.
    let mut rendered = String::with_capacity(inner.len() + marker.len());
    for (i, line) in inner.lines().enumerate() {
        if i > 0 {
            rendered.push('\n');
        }
        if i == 0 {
            rendered.push_str(marker);
        } else if !line.is_empty() {
            // Las lineas en blanco se quedan vacias: sangrarlas dejaria
            // espacios al final que `normalize_text` quitaria de todas formas.
            rendered.push_str(LIST_INDENT);
        }
        rendered.push_str(line);
    }
    push_line(out, &rendered);
}

/// La url de la marca `link` de un nodo `text`, si la lleva y no esta vacia.
///
/// Devuelve `None` tambien cuando el `href` falta o viene vacio: emitir
/// `[texto]()` seria peor que el texto solo, porque aparenta un enlace que no
/// lleva a ningun sitio. Sin `unwrap()`: todo el camino va por `.get()`, y un
/// ADF con la forma cambiada degrada a solo-texto.
fn link_href(obj: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let marks = obj.get("marks")?.as_array()?;
    marks
        .iter()
        .find(|m| m.get("type").and_then(|t| t.as_str()) == Some("link"))
        .and_then(|m| m.get("attrs"))
        .and_then(|a| a.get("href"))
        .and_then(|h| h.as_str())
        .filter(|h| !h.is_empty())
}

/// Anade `s` como bloque: separado del contenido previo por una linea en blanco.
///
/// DENTRO DE UN ITEM de lista no separa: se comporta como `push_line`. Un item
/// puede llevar parrafos y una sublista, y la linea en blanco entre ellos rompe
/// el item en pedazos que se leen como elementos sueltos —justo la jerarquia que
/// esto existe para conservar—, ademas de gastar una linea por nivel a 80x24.
/// Nada se pierde: el texto sigue entero, solo sin el hueco.
fn push_block(out: &mut Sink, s: &str) {
    if out.in_list_item {
        push_line(out, s);
        return;
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push(if out.ends_with("\n") { "\n" } else { "\n\n" });
    }
    out.push(s);
    out.push("\n\n");
}

/// Anade `s` en su propia linea, sin linea en blanco de por medio.
fn push_line(out: &mut Sink, s: &str) {
    if !out.is_empty() && !out.ends_with("\n") {
        out.push("\n");
    }
    out.push(s);
    out.push("\n");
}

/// Deja la salida presentable: sin espacios al final de linea, sin mas de dos
/// saltos seguidos y sin sobrantes en los extremos.
///
/// No es cosmetica: un ADF real genera parrafos vacios con muchisima facilidad
/// (basta pulsar Enter dos veces en el editor de Jira), y sin esto una
/// descripcion de cuatro frases sale con diez lineas en blanco por medio y no
/// cabe en una pantalla.
fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blanks = 0usize;
    for line in s.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blanks += 1;
            // Como mucho UNA linea en blanco seguida, que es lo que separa dos
            // parrafos; a partir de ahi solo es hueco.
            if blanks > 1 || out.is_empty() {
                continue;
            }
            out.push('\n');
            continue;
        }
        blanks = 0;
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

/// El prefijo mas largo de `s` que cabe en `max` bytes sin partir un caracter.
///
/// `floor_char_boundary` haria esto en una linea, pero sigue siendo inestable en
/// el compilador estable, asi que se busca la frontera con `char_indices`.
///
/// Es la misma necesidad que en `orchestrator::truncate_to_bytes` y no la misma
/// funcion a proposito: alli el tope lo impone el sistema de ficheros sobre un
/// nombre, aqui lo imponemos nosotros sobre un texto, y unir las dos ataria dos
/// modulos por un detalle que solo comparten de casualidad. Ademas cruzaria la
/// frontera al reves: `jira.rs` no depende del orquestador.
fn cut_at_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let end = s
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|i| *i <= max)
        .last()
        .unwrap_or(0);
    &s[..end]
}

/// Construye el ADF de un comentario a partir de texto plano.
///
/// Es el camino INVERSO de `flatten_adf`, que desmonta un ADF para leerlo. Aqui
/// hay que montarlo: la API de comentarios no acepta un string en `body`, quiere
/// un documento (`type: "doc"`, `version: 1`) con nodos dentro.
///
/// Se monta con `paragraph` y `text` a secas, sin marcas ni paneles, y es
/// deliberado: cuanto menos ADF se genere, menos hay que mantener cuando el
/// formato cambie. Un parrafo por linea del texto, porque un `text` con `\n`
/// dentro Jira lo pinta como una linea sola y el salto se perderia — que es
/// perder informacion en silencio.
///
/// Las lineas vacias se descartan al partir, y no se convierten en parrafos
/// vacios: un `paragraph` sin `content` es valido, pero Jira lo pinta como un
/// hueco y aqui no separa nada.
///
/// El prefijo `ckan · ` va en el PRIMER parrafo y no en uno propio: es la firma
/// de la primera frase, no una linea aparte, y gastar un renglon en ella haria
/// mas alto cada comentario en la tarjeta.
fn comment_doc(text: &str) -> serde_json::Value {
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.trim().is_empty())
        .collect();
    // Un texto vacio tiene que dar igualmente un documento valido: `content`
    // vacio lo rechaza la API con un 400, y quien llama recibiria un error de
    // Jira por algo que se decidio aqui.
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines[0] = format!("{}{}", COMMENT_PREFIX, lines[0]);

    let content: Vec<serde_json::Value> = lines
        .into_iter()
        .map(|l| {
            serde_json::json!({
                "type": "paragraph",
                "content": [{ "type": "text", "text": l }],
            })
        })
        .collect();

    serde_json::json!({
        "type": "doc",
        "version": 1,
        "content": content,
    })
}

/// Una transicion tal y como la ofrece Jira DESDE EL ESTADO ACTUAL de la story.
///
/// Los tres campos son distintos y confundirlos es el bug clasico de esta API:
/// la transicion se LLAMA "Start Progress" (`name`) pero el estado al que
/// LLEVA es "In Progress" (`to`). Quien quiere mover una story piensa en el
/// destino, asi que se resuelve por `to`; ver `find_transition`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    /// El identificador que hay que enviar en el POST. No es estable entre
    /// proyectos: se resuelve en cada llamada, nunca se guarda.
    pub id: String,
    /// La ACCION ("Start Progress"). Se conserva para poder registrar que se
    /// hizo con el nombre que el usuario ve en Jira.
    pub name: String,
    /// El ESTADO DESTINO ("In Progress"). Es por lo que se busca.
    pub to: String,
}

#[derive(Debug)]
pub enum JiraError {
    /// Credenciales rechazadas (401) o sin permiso sobre el recurso (403).
    Unauthorized { status: u16, url: String },
    /// No hay ninguna transicion al destino pedido desde el estado actual.
    ///
    /// `available` es OBLIGATORIO y no un adorno: sin el, el usuario no puede
    /// distinguir entre haber escrito mal el nombre y que su workflow no
    /// permita ese salto, que son dos arreglos completamente distintos. Es un
    /// caso real y MEDIDO: RM no tiene estado `Blocked` y VT si, asi que el
    /// mismo destino falla en un proyecto y funciona en el otro.
    ///
    TransitionUnavailable {
        key: String,
        target: String,
        /// Los destinos que SI estaban disponibles (`to`, no `name`).
        available: Vec<String>,
    },
    /// El proyecto no existe o no es visible con estas credenciales.
    ProjectNotFound { project: String },
    /// El issue no existe o no es visible con estas credenciales.
    ///
    /// Variante aparte de `ProjectNotFound` porque el arreglo es OTRO: un
    /// proyecto que no existe se arregla en el `[[mapping]]` del config.toml,
    /// pero una clave de issue mal escrita no esta en ningun fichero. Mandar al
    /// usuario a revisar el config por un `RM-99999` seria mandarlo a buscar
    /// donde no esta.
    IssueNotFound { key: String },
    /// Cualquier otro codigo de estado inesperado.
    Http {
        status: u16,
        url: String,
        body: String,
    },
    /// No se pudo hablar con el servidor (DNS, TLS, timeout, cable).
    Network { url: String, source: String },
    /// Lo mismo, pero durante el POST que ejecuta una transicion.
    ///
    /// Variante aparte de `Network` a proposito, y no por gusto de tener mas
    /// variantes: en una LECTURA fallida no ha pasado nada y basta con
    /// reintentar. En la ESCRITURA no se sabe si la peticion llego al servidor
    /// antes de cortarse, asi que el cambio PUEDE haberse aplicado o no. Decir
    /// "no se pudo mover" seria afirmar algo que no consta, y el usuario se
    /// quedaria con una story movida creyendo que no lo esta.
    ///
    WriteNetwork {
        key: String,
        target: String,
        url: String,
        source: String,
    },
    /// Respondio, pero con algo que no encaja con lo que esperabamos.
    BadResponse { url: String, source: String },
    /// El binario de un adjunto llego (o no) pero no se pudo dejar en disco.
    ///
    /// Variante aparte de `Network` y `Http` porque el fallo NO es de Jira: el
    /// disco esta lleno, el destino no se puede crear, o la copia se corto a
    /// mitad. Decir "no se pudo hablar con Jira" mandaria al usuario a mirar la
    /// red cuando el problema esta en su maquina.
    DownloadFailed {
        filename: String,
        dest: String,
        source: String,
    },
}

impl fmt::Display for JiraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JiraError::Unauthorized { status, url } => write!(
                f,
                "Jira rejected the credentials ({} from {}). Check [jira].email and [jira].token: \
the token must be an Atlassian API token for that account, not your password, and it must not be revoked. \
Create one at https://id.atlassian.com/manage-profile/security/api-tokens",
                status, url
            ),
            JiraError::TransitionUnavailable {
                key,
                target,
                available,
            } => {
                write!(f, "cannot move {} to \"{}\": ", key, target)?;
                // Los dos casos se distinguen porque el arreglo es distinto: sin
                // ninguna transicion disponible no hay nada que teclear mejor, y
                // sugerir revisar el nombre mandaria a buscar donde no esta.
                if available.is_empty() {
                    write!(
                        f,
                        "Jira offers no transitions at all from its current state. \
Check that the account can transition this issue and that the workflow is not blocking it."
                    )
                } else {
                    write!(
                        f,
                        "that is not one of the states it can move to right now. Available: {}. \
Use one of those, or add the state to the project workflow in Jira.",
                        available.join(", ")
                    )
                }
            }
            JiraError::ProjectNotFound { project } => write!(
                f,
                "project {} does not exist or is not visible to this account. \
Check the project key in the [[mapping]] block and that the account can browse that project.",
                project
            ),
            JiraError::IssueNotFound { key } => write!(
                f,
                "issue {} does not exist or is not visible to this account. \
Check the issue key, and that the account can browse the project it belongs to.",
                key
            ),
            JiraError::Http { status, url, body } => write!(
                f,
                "{} answered {} for {}{}",
                // Cuando el cuerpo no es de Jira, decir "Jira answered" seria
                // afirmar justo lo que esta en duda.
                if body == NOT_A_JIRA { "the server" } else { "Jira" },
                status,
                url,
                if body.is_empty() {
                    String::new()
                } else {
                    format!(": {}", body)
                }
            ),
            JiraError::Network { url, source } => write!(
                f,
                "cannot reach {}: {}. Check the network and that [jira].url points at your Atlassian site.",
                url, source
            ),
            // El verbo tiene que describir lo que de verdad ocurrio, y lo que
            // ocurrio es que NO SE SABE. Nada de "failed to move": el POST pudo
            // llegar y aplicarse antes de que se cortara la respuesta.
            JiraError::WriteNetwork {
                key,
                target,
                url,
                source,
            } => write!(
                f,
                "lost contact with {} while moving {} to \"{}\": {}. \
The change MAY OR MAY NOT have been applied: the request was sent but the answer never arrived. \
Check the current state of {} in Jira before retrying, or this could move it twice.",
                url, key, target, source, key
            ),
            // La coletilla "The Jira API may have changed" solo vale cuando lo
            // que fallo fue encajar un JSON con nuestros tipos. Para un cuerpo
            // que NI SIQUIERA es JSON la causa medida es otra —un token caducado
            // que devuelve la pagina de login con un 200— y mandar ahi al
            // usuario a pensar que la API cambio le haria buscar donde no esta.
            // Esos dos casos traen su propio arreglo dentro de `source`, asi que
            // no se les anade nada.
            JiraError::BadResponse { url, source } => {
                write!(f, "unexpected answer from {}: {}", url, source)?;
                if source.starts_with(NOT_JSON)
                    || source.starts_with(NOT_MOVED)
                    || source == NOT_A_COMMENT
                {
                    write!(f, ".")
                } else {
                    write!(f, ". The Jira API may have changed.")
                }
            }
            JiraError::DownloadFailed {
                filename,
                dest,
                source,
            } => write!(
                f,
                "could not save the attachment {} to {}: {}. Check that the path is writable and has free space.",
                filename, dest, source
            ),
        }
    }
}

/// Cliente ligado a un sitio de Jira y a unas credenciales.
///
/// Sin `Debug` derivado: la cabecera de autenticacion lleva el token en base64,
/// que es reversible. Un `{:?}` sobre el cliente lo filtraria en claro.
///
/// `Clone` so the background reload and review cycle can take their own copy
/// to a worker thread; `ureq::Agent` is reference counted, so this is cheap.
#[derive(Clone)]
pub struct JiraClient {
    base: String,
    /// Valor completo de la cabecera `Authorization`, ya montado. Se calcula
    /// una vez y se guarda envuelto en `Secret` por la misma razon que el
    /// token: base64 no es cifrado.
    auth: Secret,
    agent: ureq::Agent,
    /// El agente del camino del POLLING, con los topes cortos
    /// (`POLL_CONNECT_TIMEOUT` / `POLL_READ_TIMEOUT`).
    ///
    /// Es un agente APARTE y no una configuracion que se cambie sobre la marcha
    /// porque los topes de `ureq` viven en el agente: mutarlos por peticion seria
    /// un estado compartido que la siguiente llamada del OTRO camino heredaria,
    /// y el camino que el usuario pidio acabaria cortandose a los 3 s sin que
    /// nadie lo hubiera decidido.
    poll_agent: ureq::Agent,
    /// Hasta cuando puede seguir hablando el camino del ciclo de reviews. `None`
    /// —lo normal— es el camino que el usuario pidio, sin deadline de conjunto.
    ///
    /// Va en el cliente y no en cada firma porque lo que acota es un CAMINO
    /// entero (`apply_changes_requested` y todo lo que llame), y pasarlo por
    /// parametro obligaria a que cada funcion intermedia se acordara de
    /// reenviarlo — la que se olvidara dejaria su peticion sin acotar y el tope
    /// volveria a no sumarse, que es el defecto entero por la puerta de atras.
    deadline: Option<Instant>,
}

/// Un `Transport` de `ureq` que REANUDA la llamada al sistema cuando el nucleo la
/// interrumpe con `EINTR`.
///
/// # El defecto: una interrupcion NORMAL se contaba como "perdi el contacto"
///
/// `EINTR` no es un fallo de red: es lo que el nucleo devuelve cuando llega una
/// senal mientras el proceso esta dentro de un `read()` o un `write()`. El
/// contrato de POSIX dice que la operacion NO se hizo —cero bytes movidos— y que
/// hay que repetirla. `ureq` 3.3 no lo hace: su `TcpTransport::await_input`
/// traduce `WouldBlock` y `TimedOut`, y cualquier otro error lo devuelve tal
/// cual (`Error::Io`). Ese error sube hasta `apply_changes_requested` y sale por
/// la barra como
///
///   lost contact with .../rest/api/3/issue/RM-100/comment while moving RM-100
///   to "comment": io: Interrupted system call (os error 4)
///
/// que le dice al usuario que su tarjeta PUEDE haberse movido y que vaya a
/// mirarlo a mano, cuando lo que paso es que el POST ni siquiera llego a salir.
/// Decidir con el sintoma —"no contesta"— en vez de con la causa —"me
/// interrumpieron"— convierte una interrupcion rutinaria en una alarma.
///
/// MEDIDO en la condicion en la que aparece —la suite ENTERA a 24 hilos con la
/// maquina cargada, que es la que genera senales a chorro por los procesos que
/// arrancan y mueren—: ver el numero en el mensaje del commit. Aislado NUNCA
/// aparece: seis pasadas del test a solas con los mismos 12 spinners, seis
/// verdes. La senal la traen los OTROS tests.
///
/// # Por que se reintenta AQUI y no la peticion entera
///
/// Porque son cosas distintas y confundirlas seria mucho peor que el defecto.
/// Reintentar la PETICION volveria a mandar el POST, y este modulo dice desde su
/// cabecera que el POST no se reintenta: un comentario duplicado o una tarjeta
/// movida dos veces es dano en el tablero del usuario. Lo que se repite aqui es
/// la LLAMADA AL SISTEMA, que por contrato no movio ni un byte — la peticion es
/// la misma, el socket es el mismo, y para el servidor no ha pasado nada.
///
/// # Un `EINTR` SI REGALA TIEMPO, y por eso la reanudacion va acotada
///
/// Aqui habia escrita una premisa FALSA —"`ureq` re-arma el tope del socket en
/// cada vuelta, asi que un `EINTR` no regala tiempo"— y justificaba con ella que
/// esto no tocaba ningun tope. No es cierto, y se ve en la fuente de `ureq`
/// 3.3.0 (`unversioned/transport/tcp.rs:178`): `maybe_update_timeout` solo llama
/// a `set_read_timeout` CUANDO EL VALOR CAMBIA
///
///   if maybe_timeout != *previous { (f)(stream, ...)?; *previous = ...; }
///
/// y la reanudacion de aqui vuelve a entrar con EL MISMO `timeout`, asi que la
/// rama no se toma y el socket NUNCA se re-arma. Cada `read()` reanudado arranca
/// su `SO_RCVTIMEO` entero otra vez: el tope pasa de ser "3 s en total" a "3 s
/// ENTRE DOS SENALES".
///
/// MEDIDO, no razonado. Sonda aparte con ESTE MISMO transporte encadenado como
/// en produccion, contra un servidor que ACEPTA y no contesta NUNCA, con
/// `timeout_recv_response` = 3 s (el `POLL_READ_TIMEOUT` de ckan) y la senal
/// mandada desde otro hilo —regimen trivial: los `gh` que arrancan y mueren ya
/// lo producen—. Tres pasadas de cada una, maquina libre:
///
///   sin senales           -> 3,02 / 3,05 / 3,02 s   (el tope declarado)
///   una senal cada 2,5 s  -> 5,00 / 5,00 / 5,00 s   (el tope, reiniciado una vez)
///
/// Las dos acaban en `timeout: receive response`, o sea que lo que cambia no es
/// el desenlace sino LO QUE CUESTA LLEGAR A EL.
///
/// O sea que el margen real es MENOR que el declarado. La cota `45 + (1+8+6) =
/// 60` aguanta —esos 5,00 s siguen por debajo de los 6 s de
/// `POLL_WRITE_BUDGET`, y `check_deadline` corta la segunda peticion antes de
/// mandarla—, pero aguanta con menos holgura de la que aquel comentario hacia
/// creer, y por eso el numero se escribe en vez de la premisa.
///
/// Lo que impide que ese regalo sea INFINITO es la cota de `await_input`: ver
/// alli, con su test.
///
/// # La clase, no la instancia: el barrido, MEDIDO entero
///
/// Es EL MISMO arreglo que `testtmp::read_uninterrupted` hace en los servidores
/// fixture, aplicado al otro lado del cable. Un `EINTR` que se tragan los
/// fixtures y no el cliente deja el defecto vivo justo en el codigo que el
/// usuario ejecuta.
///
/// El barrido anterior miraba SOLO las dos lecturas y con eso exculpaba a los
/// demas modulos, que es la instancia y no la clase —el defecto que este
/// proyecto ya ha pagado seis veces—. Repetido sobre TODAS las familias de
/// llamada que ckan usa, cada una en su sonda, con un manejador propio SIN
/// `SA_RESTART` (si lo llevara, el nucleo reanudaria por debajo y la sonda no
/// mediria nada) y una tormenta de senales de verdad:
///
///   read                     -> Err(Interrupted, os error 4)   <- EL AGUJERO
///   read_to_end              -> Ok, nunca Interrupted           (reanuda dentro)
///   write_all                -> Ok, con 82 senales entregadas   (reanuda dentro)
///   io::copy                 -> Ok(1048576), 81 senales         (reanuda dentro)
///   Child::wait              -> Ok, nunca Interrupted           (cvt_r reintenta)
///   Command::output          -> Ok, nunca Interrupted
///   Child::try_wait          -> Ok en 545.532 sondeos, 0 errores
///   Receiver::recv_timeout   -> Ok, nunca Interrupted
///
/// (`io::copy` es la que baja un adjunto a disco en `download_attachment`;
/// `write_all` la que usa `tmux::copy`. Las dos se midieron con la tormenta
/// ESPACIADA a 10 ms: la tormenta apretada mata de hambre al proceso hijo y lo
/// que se mediria entonces seria la CPU robada, no el `EINTR` — un fixture mal
/// escrito que parece un fallo del codigo, que es el otro defecto recurrente de
/// este proyecto. Con la tormenta apretada `write_all` no volvia; con la
/// espaciada vuelve en 1,01 s y con 82 senales entregadas encima.)
///
/// `try_wait` merece su propia nota porque es donde apuntaba la sospecha —su
/// `cvt` va pelado, sin el `cvt_r` que si lleva `wait`—. NO puede devolver
/// `EINTR`: usa `WNOHANG`, y una llamada que no BLOQUEA no tiene donde ser
/// interrumpida. Medido contra el syscall crudo, saltandose la stdlib:
///
///   waitpid BLOQUEANTE     ->  30.259 llamadas,  30.258 con EINTR
///   waitpid(WNOHANG)       -> 239.385 llamadas,       0 con EINTR
///
/// y con la SONDA DE CONTROL que hace falta para que ese 0 signifique algo: el
/// manejador conto 456.464 senales ENTREGADAS durante ese mismo bucle. La
/// tormenta estaba viva; el 0 es una propiedad de `WNOHANG`, no una sonda muda.
/// Por eso los bucles de `github::run` y `worktree::status_within` no necesitan
/// reanudar el sondeo — aunque su brazo `Err` si necesitaba otra cosa, y la
/// tiene: ver `github::run`.
///
/// O sea que el agujero era este, y sigue siendo el unico — pero ahora eso esta
/// MEDIDO sobre las siete familias, no supuesto desde dos.
#[derive(Debug)]
struct Uninterrupted<T>(T);

impl<T: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Transport
    for Uninterrupted<T>
{
    fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
        self.0.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<(), ureq::Error> {
        // AQUI NO SE REINTENTA, Y ES DELIBERADO. La simetria con `await_input`
        // seria un defecto, no una virtud: este metodo manda `amount` bytes
        // ENTEROS y no dice cuantos llevaba mandados cuando lo interrumpieron.
        // Repetir la llamada volveria a mandar desde el principio, asi que un
        // `EINTR` a mitad de escritura DUPLICARIA los bytes ya enviados y
        // rompereria la peticion HTTP por el medio — bastante peor que el error
        // que se esta arreglando.
        //
        // Y por lo que se ha visto tampoco hace falta: el `EINTR` que llega al
        // usuario —el MEDIDO, con su traza— sale siempre de la lectura, nunca de
        // aqui. `TcpTransport::transmit_output` escribe con `write_all` de la
        // stdlib, que documenta que reanuda el `EINTR` ella misma.
        //
        // Eso ULTIMO no lo he medido, y por eso no se escribe como si lo
        // estuviera: la sonda que si corrio compara las dos LECTURAS, que es
        // donde estaba el defecto, con el mismo socket y la misma tormenta de
        // senales —
        //
        //   read        -> Err(Interrupted, os error 4)
        //   read_to_end -> nunca Interrupted (reanuda por dentro)
        //
        // — y lo que ese contraste demuestra es que la reanudacion de dentro de
        // la stdlib existe y funciona; que `write_all` la tenga sale de su
        // documentacion, no de una medida mia. Da igual para la decision: aunque
        // NO la tuviera, el bucle de aqui seguiria siendo el arreglo equivocado
        // por lo dicho arriba. Lo correcto entonces seria un transporte que
        // llevara la cuenta de lo escrito, y reintentar a ciegas seria peor que
        // no hacer nada.
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(
        &mut self,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<bool, ureq::Error> {
        // ESTA es la mitad por la que entra el defecto medido: `TcpTransport`
        // hace un `read()` pelado, y un `read()` pelado NO reanuda solo. La
        // decision de cuando reanudar y cuando rendirse vive en
        // `resume_while_interrupted`, que es donde esta atada por sus tests: aqui
        // solo se le pasa la llamada de verdad.
        resume_while_interrupted(timeout, Instant::now, || self.0.await_input(timeout))
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// Si este error de `ureq` es la interrupcion del nucleo y no otra cosa.
///
/// Se decide con el error TIPADO —la variante `Io` y el `ErrorKind`—, no mirando
/// la cadena por dentro: `Interrupted system call` es el texto de esta libc y de
/// este idioma del sistema, y un `contains("Interrupted")` dejaria de reconocerlo
/// en cuanto cambiara cualquiera de los dos. Aqui la comparacion es contra el
/// codigo, que no depende de como se escriba.
fn is_interrupted(e: &ureq::Error) -> bool {
    matches!(e, ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::Interrupted)
}

/// Repite `call` mientras el nucleo la interrumpa, PERO NO PARA SIEMPRE.
///
/// Esta separada del `Transport` —y recibe el reloj y la llamada por
/// parametro— porque asi es la DECISION lo que se puede atar con tests, sin
/// necesitar un socket real ni una tormenta de senales de verdad. El
/// transporte se limita a pasarle su `await_input`. Un bucle de reanudacion sin
/// test es codigo de produccion nuevo donde el cuelgue infinito pasa la suite
/// entera sin que nadie se entere.
///
/// # Por que hay una cota
///
/// El tope de lectura de `ureq` es el del SOCKET (`set_read_timeout`), o sea POR
/// LLAMADA: cada `read()` que se reanuda arranca su cuenta otra vez, porque
/// `maybe_update_timeout` no re-arma nada si el valor no cambia (ver el doc de
/// `Uninterrupted`, con el numero medido). Reanudar sin cota convertiria
/// `POLL_READ_TIMEOUT` en "3 s ENTRE DOS SENALES" en vez de "3 s en total", y
/// bajo una tormenta sostenida una peticion colgada no venceria NUNCA: el
/// defecto que este proyecto persigue —un tope que deja de sumar contra el
/// periodo del ciclo— reintroducido por el codigo que venia a arreglar otra cosa.
///
/// # Y por que lo que sale al agotarla es un `Timeout` TIPADO
///
/// Antes se devolvia el `Interrupted` CRUDO, y eso le sacaba al usuario, palabra
/// por palabra, la linea que este mismo modulo documenta como el defecto:
///
///   lost contact with .../issue/RM-100/comment while moving RM-100 to
///   "comment": io: Interrupted system call (os error 4)
///
/// o sea "tu tarjeta PUEDE haberse movido, ve a mirarlo a mano" cuando el POST
/// no llego a salir. Y era ADEMAS un error mal tipado: agotar la cota no es "me
/// interrumpieron", es "se acabo el plazo de leer" — exactamente lo mismo que
/// pasa sin ninguna senal por medio. Asi que se devuelve lo que `ureq` devuelve
/// en ese caso, `Error::Timeout(timeout.reason)`, que sale por la barra como
/// `timeout: receive response`. Se decide con el TIPO y no con el sintoma, que
/// es la regla que `is_interrupted` ya aplica del otro lado.
///
/// `now` entra por parametro para que el test pueda gastar la cota sin esperar
/// segundos de reloj.
fn resume_while_interrupted<T>(
    timeout: ureq::unversioned::transport::NextTimeout,
    now: impl Fn() -> Instant,
    mut call: impl FnMut() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    let started = now();
    let cap = timeout.not_zero();
    loop {
        match call() {
            Err(e) if is_interrupted(&e) => {
                // `None` es "sin plazo" en `ureq` (`not_zero`), y ahi la unica
                // cota es la del socket: se reanuda igual, porque el socket
                // sigue teniendo la suya.
                if cap.is_some_and(|c| now().duration_since(started) >= *c) {
                    return Err(ureq::Error::Timeout(timeout.reason));
                }
                continue;
            }
            other => return other,
        }
    }
}

/// El conector que envuelve lo que `ureq` monte en `Uninterrupted`.
///
/// Va ENCADENADO DETRAS del `DefaultConnector` y no en su lugar: lo que decide
/// como se abre el socket —TCP, proxy, TLS con rustls— sigue siendo suyo, y
/// esto solo envuelve el transporte que salga. Sustituirlo obligaria a
/// reimplementar esa cadena aqui, que es codigo de una dependencia copiado a
/// mano y con TLS por medio.
#[derive(Debug)]
struct UninterruptedConnector;

impl<In: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Connector<In>
    for UninterruptedConnector
{
    type Out = Uninterrupted<In>;

    fn connect(
        &self,
        _details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(Uninterrupted))
    }
}

/// El agente de `ureq` que ckan usa SIEMPRE, con la reanudacion del `EINTR`
/// puesta.
///
/// Es UNA funcion y no dos copias del mismo `with_parts` porque los dos agentes
/// del cliente —el del usuario y el del polling— solo se diferencian en los
/// topes: con dos copias, la que se olvidara de encadenar el conector dejaria
/// uno de los dos caminos sin arreglo, que es exactamente el defecto de "la
/// instancia y no la clase" por la puerta de atras.
fn agent_with(config: ureq::config::Config) -> ureq::Agent {
    use ureq::unversioned::transport::DefaultConnector;
    ureq::Agent::with_parts(
        config,
        with_resume(DefaultConnector::new()),
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

/// PONE LA REANUDACION DEL `EINTR` detras de la cadena que se le pase.
///
/// Es UNA funcion —y no un `.chain(...)` suelto dentro de `agent_with`— para que
/// el test pueda montarla sobre un transporte de mentira y comprobar que lo que
/// sale REANUDA de verdad. Sin esto, la unica forma de atar el arreglo era
/// construir un `Uninterrupted` en el propio test, que ata el TIPO pero no EL
/// CABLE: quitar el `.chain(...)` de produccion seguia pasando las 511 pruebas
/// en verde, que es exactamente como este arreglo llego a estar sin ni un test.
fn with_resume<C, In>(chain: C) -> impl ureq::unversioned::transport::Connector<In>
where
    In: ureq::unversioned::transport::Transport,
    C: ureq::unversioned::transport::Connector<In>,
{
    chain.chain(UninterruptedConnector)
}

impl JiraClient {
    pub fn new(cfg: &JiraConfig) -> JiraClient {
        // Auth basica de Jira Cloud: email + API token. El par va en base64,
        // que NO protege nada; es solo el transporte que exige el estandar.
        // Lo que protege de verdad es el TLS, y por eso `config.rs` rechaza al
        // parsear cualquier url que no sea https:// (ver REQUIRED_SCHEME): sin
        // esa garantia previa, esta cabecera saldria en claro por la red.
        let raw = format!("{}:{}", cfg.email, cfg.token.expose());
        let auth = format!("Basic {}", base64(raw.as_bytes()));

        // Los dos agentes se montan con `agent_with`, que es quien encadena la
        // reanudacion del `EINTR`. Ver `Uninterrupted`.
        let agent = agent_with(
            ureq::Agent::config_builder()
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .timeout_recv_response(Some(READ_TIMEOUT))
                .timeout_recv_body(Some(READ_TIMEOUT))
                // Que un 4xx no sea un error de transporte: queremos el codigo
                // para distinguir credenciales malas (401) de proyecto inexistente
                // (404), y con el error generico de ureq se perderia el matiz.
                .http_status_as_error(false)
                .build(),
        );

        // El del ciclo de reviews: mismos ajustes, otros topes. Ver
        // `POLL_CONNECT_TIMEOUT`.
        let poll_agent = agent_with(
            ureq::Agent::config_builder()
                .timeout_connect(Some(POLL_CONNECT_TIMEOUT))
                .timeout_recv_response(Some(POLL_READ_TIMEOUT))
                .timeout_recv_body(Some(POLL_READ_TIMEOUT))
                .http_status_as_error(false)
                .build(),
        );

        JiraClient {
            base: cfg.url.clone(),
            auth: Secret::new(auth),
            agent,
            poll_agent,
            deadline: None,
        }
    }

    /// El MISMO cliente, acotado al camino del ciclo de reviews: sus peticiones
    /// usan los topes cortos del polling y ademas comparten un deadline
    /// (`POLL_WRITE_DEADLINE`) para TODO el camino.
    ///
    /// Lo que el camino acaba costando NO es ese deadline sino
    /// `POLL_WRITE_BUDGET`, que le suma la peticion en vuelo: ver alli.
    ///
    /// Devuelve un cliente nuevo y no muta este porque el acotado es una
    /// propiedad DEL CAMINO, no del cliente: el ciclo de reviews lo pide para una
    /// story y lo suelta al acabarla, mientras el cliente de siempre —el de las
    /// acciones que el usuario pide— sigue con sus topes generosos. Con un `mut`
    /// sobre el compartido, una story que se colgara dejaria al arranque de la
    /// siguiente heredando un deadline ya vencido.
    ///
    /// `deadline` es cuanto se deja EMPEZAR peticiones nuevas, o sea
    /// `POLL_WRITE_DEADLINE` en produccion; entra por parametro y no se lee de la
    /// constante para que los tests puedan bajarlo sin esperar los segundos de
    /// verdad, con la misma costura que `app::review_budget_of`.
    ///
    /// No clona el agente ni las credenciales de nuevo: `ureq::Agent` es un
    /// puntero contado y `Secret` se copia una vez por story, que es el coste de
    /// no cruzar la frontera de este modulo con un parametro por firma.
    pub fn within(&self, deadline: Duration) -> JiraClient {
        JiraClient {
            base: self.base.clone(),
            auth: self.auth.clone(),
            agent: self.agent.clone(),
            poll_agent: self.poll_agent.clone(),
            deadline: Some(Instant::now() + deadline),
        }
    }

    /// El agente que toca: el corto cuando el camino esta acotado, el general
    /// cuando lo pidio el usuario. Ver `within`.
    fn agent(&self) -> &ureq::Agent {
        match self.deadline {
            Some(_) => &self.poll_agent,
            None => &self.agent,
        }
    }

    /// Falla si el deadline del camino ya vencio, ANTES de salir a la red.
    ///
    /// Es lo que convierte un tope POR PETICION en un tope DEL CAMINO: sin esto,
    /// cuatro peticiones cortas suman cuatro veces su tope y el conjunto se sale
    /// igual del margen del ciclo.
    ///
    /// El error es `Network` y no uno nuevo a proposito: para quien llama esto es
    /// lo mismo que un Jira que no contesta —no se sabe si la escritura se
    /// aplico— y ya hay un camino que lo trata bien, con su aviso. Un error nuevo
    /// obligaria a decidir otra vez en cada sitio que lo mira, y alguno se
    /// olvidaria.
    fn check_deadline(&self, url: &str) -> Result<(), JiraError> {
        match self.deadline {
            Some(d) if Instant::now() >= d => Err(JiraError::Network {
                url: url.to_string(),
                source: format!(
                    "the review cycle's {} s budget for Jira ran out",
                    POLL_WRITE_DEADLINE.as_secs()
                ),
            }),
            _ => Ok(()),
        }
    }

    /// Comprueba que las credenciales valen y devuelve con quien se conecta.
    ///
    /// Hay que llamarlo ANTES de listar: ver el comentario de `MYSELF_PATH`.
    /// Una busqueda con token invalido devuelve 200 y cero issues, asi que sin
    /// esta comprobacion un token caducado se presentaria como "no hay stories"
    /// y el usuario buscaria el fallo en el sitio equivocado.
    pub fn verify_credentials(&self) -> Result<Account, JiraError> {
        let url = format!("{}{}{}", self.base, API_BASE, MYSELF_PATH);
        let req = self
            .agent()
            .get(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json");

        let mut resp = self.send(req, &url, "")?;
        resp.body_mut()
            .read_json::<Account>()
            .map_err(|e| JiraError::BadResponse {
                url: url.clone(),
                source: e.to_string(),
            })
    }

    /// Comprueba que el proyecto existe y devuelve su identidad real.
    ///
    /// Hay que llamarlo ANTES de listar: ver el comentario de
    /// `PROJECT_SEARCH_PATH`. Una busqueda sobre un proyecto inexistente
    /// devuelve 200 y cero issues, indistinguible de un proyecto vacio, asi que
    /// sin esta comprobacion una errata en el config.toml se presentaria como
    /// "0 stories" y mandaria al usuario a buscar el fallo donde no esta.
    ///
    /// Acepta lo mismo que JQL: la clave (`RM`) o el nombre (`revolucionmusic`).
    pub fn resolve_project(&self, project_key: &str) -> Result<Project, JiraError> {
        let url = format!("{}{}{}", self.base, API_BASE, PROJECT_SEARCH_PATH);
        let req = self
            .agent()
            .get(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json")
            .query("query", project_key)
            .query("maxResults", PAGE_SIZE);

        let mut resp = self.send(req, &url, project_key)?;
        let page: ProjectPage =
            resp.body_mut()
                .read_json::<ProjectPage>()
                .map_err(|e| JiraError::BadResponse {
                    url: url.clone(),
                    source: e.to_string(),
                })?;

        // `query` hace coincidencia PARCIAL: buscar "vortextual" devuelve el
        // proyecto "vortextual.com". Aceptar cualquier resultado convertiria una
        // clave truncada en un acierto silencioso sobre otro proyecto, que es
        // justo el fallo que este metodo existe para evitar. Exigimos igualdad
        // exacta con la clave o con el nombre.
        page.values
            .into_iter()
            .find(|p| {
                p.key.eq_ignore_ascii_case(project_key)
                    || p.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(project_key))
            })
            .ok_or_else(|| JiraError::ProjectNotFound {
                project: project_key.to_string(),
            })
    }

    /// Todas las stories de un proyecto.
    ///
    /// En T07 "story" es TODO issue del proyecto, sin filtrar por tipo ni por
    /// estado: que cuenta como story es decision de producto y pertenece a la
    /// vista. Aqui solo se trae el dato.
    ///
    /// Opera sobre UN proyecto y propaga su error; tolerar el fallo de un
    /// proyecto y seguir con el siguiente es decision del llamante.
    pub fn list_stories(&self, project_key: &str) -> Result<Vec<Story>, JiraError> {
        let jql = stories_jql(project_key);
        let url = format!("{}{}{}", self.base, API_BASE, SEARCH_PATH);

        let mut stories = Vec::new();
        let mut next: Option<String> = None;

        for _ in 0..MAX_PAGES {
            let page = self.search_page(&url, &jql, next.as_deref(), project_key)?;
            stories.extend(page.issues.into_iter().map(Story::from));
            match page.next_page_token {
                // Jira manda el token incluso en la ultima pagina de algunas
                // versiones; `is_last` es la senal fiable de que hemos acabado.
                Some(t) if !page.is_last.unwrap_or(false) => next = Some(t),
                _ => return Ok(stories),
            }
        }

        // Llegar aqui significa que Jira sigue ofreciendo paginas. Devolvemos
        // lo reunido en vez de fallar: una lista larga truncada sigue siendo
        // util, y el corte esta documentado en MAX_PAGES.
        Ok(stories)
    }

    /// Baja el binario de un adjunto a `dest` y devuelve cuantos bytes escribio.
    ///
    /// Vive aqui y no en el orquestador porque es un GET AUTENTICADO: MEDIDO
    /// contra el Jira real, la url de contenido sin credenciales responde 403.
    /// La cabecera de autenticacion no sale de este modulo, asi que la descarga
    /// tampoco puede.
    ///
    /// Se escribe en STREAMING con `std::io::copy`: el binario nunca se carga
    /// entero en memoria. Un adjunto de decenas de megas en un `Vec<u8>` es
    /// memoria que no hace falta gastar para acabar copiandolo a disco.
    ///
    /// Y de forma ATOMICA (`.tmp` + rename), igual que `store.rs`: una descarga
    /// cortada a mitad dejaria un PNG truncado en el worktree, y la sesion que
    /// se abre justo despues intentaria abrirlo creyendo que es la captura.
    ///
    /// `dest` lo construye el llamante ya saneado: este metodo no interpreta el
    /// nombre remoto (ver `orchestrator::safe_filename`).
    pub fn download_attachment(&self, url: &str, dest: &Path) -> Result<u64, JiraError> {
        let req = self
            .agent()
            .get(url)
            .header("Authorization", self.auth.expose())
            // El contenido es binario: pedir `application/json` haria que Jira
            // negociara otra cosa.
            .header("Accept", "*/*");

        // Vacio como `project_key`: un 404 aqui es "ese adjunto ya no esta", no
        // "ese proyecto no existe".
        let mut resp = self.send(req, url, "")?;

        // El `.tmp` va AL LADO del destino y no en el temporal del sistema: el
        // rename solo es atomico dentro del mismo sistema de ficheros, y con
        // /tmp en otro montaje (lo normal con tmpfs) degradaria a copia.
        let tmp = tmp_path(dest);
        let failed = |source: String| JiraError::DownloadFailed {
            filename: dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            dest: dest.to_string_lossy().into_owned(),
            source,
        };

        let mut file = std::fs::File::create(&tmp).map_err(|e| failed(e.to_string()))?;
        let written = std::io::copy(&mut resp.body_mut().as_reader(), &mut file);

        let written = match written {
            Ok(n) => n,
            Err(e) => {
                // Lo que se escribio a medias se barre: dejarlo seria justo el
                // fichero truncado que la escritura atomica evita.
                let _ = std::fs::remove_file(&tmp);
                return Err(failed(e.to_string()));
            }
        };
        // El rename no espera al cierre implicito: sin esto el fichero podria
        // renombrarse con bytes aun en el buffer del proceso.
        drop(file);

        if let Err(e) = std::fs::rename(&tmp, dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(failed(e.to_string()));
        }
        Ok(written)
    }

    /// Transiciones disponibles desde el estado ACTUAL de la story.
    ///
    /// Lectura pura: no mueve nada. La lista no es la de todos los estados del
    /// proyecto, sino la de los saltos que el workflow permite ahora mismo, asi
    /// que cambia segun donde este la story.
    pub fn available_transitions(&self, key: &str) -> Result<Vec<Transition>, JiraError> {
        let url = self.transitions_url(key);
        // Ver `check_deadline`: en el camino del ciclo de reviews, lo que acota es
        // el conjunto y no cada peticion.
        self.check_deadline(&url).map_err(|e| issue_404(e, key))?;
        let req = self
            .agent()
            .get(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json");

        // Vacio como `project_key`: aqui un 404 significa "ese ISSUE no
        // existe", no "ese proyecto no existe". Dejar que `send` lo tradujera a
        // `ProjectNotFound` mandaria al usuario a revisar el `[[mapping]]` del
        // config.toml por una clave de issue que no esta en ningun fichero.
        let mut resp = self.send(req, &url, "").map_err(|e| issue_404(e, key))?;
        let page: TransitionPage =
            resp.body_mut()
                .read_json::<TransitionPage>()
                .map_err(|e| JiraError::BadResponse {
                    url: url.clone(),
                    source: e.to_string(),
                })?;

        Ok(page.transitions.into_iter().map(Transition::from).collect())
    }

    /// Mueve la story al PRIMER destino de `targets` que su workflow ofrezca
    /// AHORA, resolviendo el `id` internamente y con UNA sola lectura de la lista
    /// de transiciones.
    ///
    /// ESCRIBE en el Jira del usuario. Solo se llama cuando alguien lo pide
    /// explicitamente o cuando un review pide cambios; ninguna ruta de refresco,
    /// navegacion o arranque llega aqui.
    ///
    /// Devuelve la `Transition` ejecutada y no `()`: el llamante querra registrar
    /// QUE se hizo (la accion, no solo el destino) y ya la tenemos resuelta, asi
    /// que sale gratis.
    ///
    /// SIN REINTENTOS. Si el POST falla por red, la peticion pudo haberse
    /// aplicado ya en el servidor; reintentar a ciegas moveria la story dos
    /// veces, y en un workflow con varios saltos posibles el segundo intento la
    /// dejaria en un estado que nadie pidio. Falla y se reporta (ver
    /// `JiraError::WriteNetwork`).
    ///
    /// # Por que una LISTA de destinos, y no uno con el bucle en el llamante
    ///
    /// Porque resolver el `id` cuesta un GET, asi que un bucle fuera pagaba un
    /// GET POR NOMBRE antes del POST. Los estados los configura cada proyecto
    /// (ver `orchestrator::DEV_STATES`) y el que existe en RM y VT es el TERCERO,
    /// o sea que los dos proyectos del usuario pagaban SIEMPRE cinco peticiones
    /// en `apply_changes_requested`. Dentro del ciclo de reviews eso importa el
    /// doble: el camino comparte un presupuesto de CONJUNTO
    /// (`POLL_WRITE_BUDGET`), y un presupuesto repartido entre cinco peticiones
    /// acota cada una en `tope/5` — que convierte un Jira LENTO pero sano en un
    /// Jira roto. La lista de destinos ya viene ENTERA en una lectura, asi que
    /// los candidatos se buscan EN MEMORIA y solo queda el POST del que gane.
    ///
    /// # La guarda del POST sigue en pie
    ///
    /// Un fallo que no sea "ese estado no esta disponible" NO hace probar el
    /// siguiente nombre: el POST puede haberse aplicado ya en el servidor y
    /// repetirlo con otro destino dejaria la tarjeta donde nadie pidio. Aqui eso
    /// queda mas apretado que con el bucle fuera: solo se manda UN POST, el del
    /// primer candidato que la lista ofrece, y su error se propaga tal cual. Ver
    /// `only_one_post_is_sent_even_when_the_move_fails`.
    ///
    /// El error de "ninguno vale" nombra el PRIMER candidato y no el ultimo: es
    /// el estado preferido, y con el la lista de destinos disponibles es lo que
    /// el usuario necesita para arreglar su workflow.
    pub fn transition_to_first_of(
        &self,
        key: &str,
        targets: &[&str],
    ) -> Result<Transition, JiraError> {
        let available = self.available_transitions(key)?;
        for target in targets {
            if let Some(chosen) = find_transition(&available, target) {
                // El primero que la lista ofrece, y NADA MAS: si su POST falla,
                // el error sale de aqui sin probar otro destino.
                return self.apply_transition(key, target, chosen);
            }
        }
        Err(JiraError::TransitionUnavailable {
            key: key.to_string(),
            target: targets.first().copied().unwrap_or_default().to_string(),
            available: available.iter().map(|t| t.to.clone()).collect(),
        })
    }

    /// El POST de la transicion ya resuelta. Aparte de `transition_to_first_of`
    /// porque ahi lo que hay es la ELECCION del destino, y separar las dos deja
    /// visible que la escritura ocurre UNA sola vez por llamada, por muchos
    /// candidatos que se hayan mirado en memoria.
    fn apply_transition(
        &self,
        key: &str,
        target: &str,
        chosen: Transition,
    ) -> Result<Transition, JiraError> {
        let url = self.transitions_url(key);
        let body = serde_json::json!({ "transition": { "id": chosen.id } });

        // Ver `check_deadline`. Aqui el error se reetiqueta como `WriteNetwork`
        // por lo mismo que el fallo de transporte de abajo: quedarse sin
        // presupuesto ANTES de mandar el POST y que se corte a mitad son el mismo
        // caso para quien lo lee —no se sabe si la tarjeta se movio— y llamarlos
        // distinto obligaria a decidirlo otra vez mas arriba.
        if let Err(e) = self.check_deadline(&url) {
            return Err(JiraError::WriteNetwork {
                key: key.to_string(),
                target: target.to_string(),
                url,
                source: e.to_string(),
            });
        }

        let resp = self
            .agent()
            .post(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json")
            .send_json(&body);

        let mut resp = match resp {
            Ok(r) => r,
            // El unico sitio del modulo que NO usa `send`: un fallo de
            // transporte aqui significa algo distinto que en una lectura, y hay
            // que decirlo con esas palabras.
            Err(e) => {
                return Err(JiraError::WriteNetwork {
                    key: key.to_string(),
                    target: target.to_string(),
                    url,
                    source: e.to_string(),
                })
            }
        };

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            if status == 401 || status == 403 {
                return Err(JiraError::Unauthorized { status, url });
            }
            let raw = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(issue_404(
                JiraError::Http {
                    status,
                    url,
                    body: explain_error_body(&raw),
                },
                key,
            ));
        }

        // El exito es 204 No Content: no hay cuerpo que deserializar, e
        // intentarlo convertiria un acierto en un BadResponse. Ese comentario
        // sigue siendo cierto y por eso el cuerpo VACIO pasa sin mirarlo.
        //
        // Pero se ACOTA: "sin cuerpo" no es lo mismo que "cuerpo que no es
        // JSON", y un 2xx no prueba que la escritura ocurriera. Es la misma
        // clase que se arreglo en `add_comment`, no otra instancia suelta:
        // MEDIDO en fallo PARCIAL —el GET de transiciones contesta JSON valido
        // y el POST devuelve la pagina de login con un 200— la transicion
        // devolvia `Ok` y ckan afirmaba haber movido una tarjeta que seguia
        // donde estaba. Con el token caducado COMPLETO el GET previo ya protege;
        // esto cubre el hueco que quedaba.
        //
        // No se exige NINGUN campo, al reves que en `add_comment`: alli la
        // respuesta buena trae el comentario creado y `id`/`self` distinguen
        // ese JSON de cualquier otro, mientras que aqui la respuesta buena no
        // trae nada. Lo unico que se puede exigir es que, si hay cuerpo, sea
        // JSON — que es justo lo que una pagina de login no es.
        let raw = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| JiraError::BadResponse {
                url: url.clone(),
                source: e.to_string(),
            })?;
        if raw.trim().is_empty() {
            return Ok(chosen);
        }
        match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(_) => Ok(chosen),
            Err(e) => Err(JiraError::BadResponse {
                url,
                // El cuerpo NO se interpola, por lo mismo que en `add_comment`:
                // puede ser una pagina de login entera y esto acaba en la barra
                // de estado, que no hace wrap.
                source: format!("{} ({})", NOT_MOVED, e),
            }),
        }
    }

    /// Escribe un comentario en la tarjeta, firmado por ckan.
    ///
    /// ESCRIBE en el Jira del usuario, igual que `transition_to_first_of`, y con la misma
    /// regla: SIN REINTENTOS. Un fallo de red durante el POST puede haber dejado
    /// el comentario puesto, y reintentar a ciegas dejaria la tarjeta con el
    /// mismo texto dos veces — que es justo lo que hace ilegible una tarjeta.
    ///
    /// El cuerpo va en ADF y no en texto plano: es el mismo formato que
    /// `flatten_adf` desmonta al leer una descripcion, y este es el camino
    /// inverso. Mandar un string donde la API espera un documento se rechaza con
    /// un 400.
    ///
    /// El texto del usuario NO se interpola en ninguna plantilla: viaja como el
    /// valor de un campo `text` de un nodo, y `serde_json` lo escapa al
    /// serializar. Da igual lo que traiga —comillas, `$(id)`, backticks, CJK—:
    /// para Jira es texto y para el JSON es una cadena.
    ///
    /// Devuelve `()`: la respuesta trae el comentario creado entero (id, autor,
    /// fechas, el ADF de vuelta) y nada de eso le hace falta a quien llama, que
    /// solo necesita saber si quedo escrito. Que quedara escrito SI se
    /// comprueba, mirando que el cuerpo sea JSON; ver el final del cuerpo.
    pub fn add_comment(&self, key: &str, text: &str) -> Result<(), JiraError> {
        let url = self.comment_url(key);
        let body = serde_json::json!({ "body": comment_doc(text) });

        // Ver `check_deadline`, y `apply_transition` para por que `WriteNetwork`.
        if let Err(e) = self.check_deadline(&url) {
            return Err(JiraError::WriteNetwork {
                key: key.to_string(),
                target: "comment".to_string(),
                url,
                source: e.to_string(),
            });
        }

        let resp = self
            .agent()
            .post(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json")
            .send_json(&body);

        let mut resp = match resp {
            Ok(r) => r,
            // Mismo trato que en `apply_transition` y por el mismo motivo: un fallo
            // de transporte en una ESCRITURA no es un fallo de lectura, porque
            // no se sabe si llego a aplicarse. `target` nombra la accion, que es
            // lo que el usuario reconoce en el mensaje.
            Err(e) => {
                return Err(JiraError::WriteNetwork {
                    key: key.to_string(),
                    target: "comment".to_string(),
                    url,
                    source: e.to_string(),
                })
            }
        };

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            if status == 401 || status == 403 {
                return Err(JiraError::Unauthorized { status, url });
            }
            let raw = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(issue_404(
                JiraError::Http {
                    status,
                    url,
                    body: explain_error_body(&raw),
                },
                key,
            ));
        }

        // El exito es 201 con el comentario creado en el cuerpo. NO se
        // deserializa a un tipo: leerlo campo a campo solo podria convertir un
        // acierto en un `BadResponse` por algo que no nos importa (un `author`
        // que cambia de forma, un `renderedBody` que aparece).
        //
        // Pero que el cuerpo SEA JSON si se comprueba, y esto es distinto de lo
        // anterior: un 2xx no prueba que la escritura ocurriera. MEDIDO en esta
        // instalacion, un token caducado devuelve 200 con el HTML del formulario
        // de login de Atlassian, no un 401; sin esta comprobacion ese caso se
        // reportaba como "commented" y el usuario se iba creyendo que el bloqueo
        // estaba en la tarjeta. Se pide ademas `id` o `self`, que es lo que
        // distingue el comentario creado de cualquier otro JSON que un proxy
        // pueda devolver; ninguno de los dos se USA, solo se exige.
        let raw = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| JiraError::BadResponse {
                url: url.clone(),
                source: e.to_string(),
            })?;
        match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(v) if v.get("id").is_some() || v.get("self").is_some() => Ok(()),
            Ok(_) => Err(JiraError::BadResponse {
                url,
                source: NOT_A_COMMENT.to_string(),
            }),
            Err(e) => Err(JiraError::BadResponse {
                url,
                // El cuerpo NO se interpola: puede ser una pagina de login
                // entera, y este texto acaba en la barra de estado.
                source: format!("{} ({})", NOT_JSON, e),
            }),
        }
    }

    /// La url de la PAGINA de un issue, la que se abre en un navegador.
    ///
    /// Es el unico enlace que se pone en el cuerpo de un Pull Request: quien lo
    /// lee es una persona, no un cliente de la API. Vive aqui y no en quien lo
    /// necesita porque la base del sitio es de este modulo — componerla fuera
    /// obligaria a repartir `self.base` por ahi.
    ///
    /// La clave va escapada con el mismo `encode_path_segment` que las rutas de
    /// la API: nada que venga de fuera se interpola en una url sin sanear.
    pub fn browse_url(&self, key: &str) -> String {
        format!(
            "{}{}/{}",
            self.base,
            BROWSE_PATH,
            encode_path_segment(key)
        )
    }

    /// La url de comentarios de un issue.
    fn comment_url(&self, key: &str) -> String {
        format!(
            "{}{}{}/{}{}",
            self.base,
            API_BASE,
            ISSUE_PATH,
            encode_path_segment(key),
            COMMENT_PATH
        )
    }

    /// La url de transiciones de un issue. GET y POST comparten ruta.
    fn transitions_url(&self, key: &str) -> String {
        format!(
            "{}{}{}/{}{}",
            self.base,
            API_BASE,
            ISSUE_PATH,
            encode_path_segment(key),
            TRANSITIONS_PATH
        )
    }

    /// Una pagina de resultados. Aislado para que `list_stories` solo hable de
    /// paginacion y no de HTTP.
    fn search_page(
        &self,
        url: &str,
        jql: &str,
        page_token: Option<&str>,
        project_key: &str,
    ) -> Result<SearchPage, JiraError> {
        let mut req = self
            .agent()
            .get(url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json")
            .query("jql", jql)
            .query("fields", SEARCH_FIELDS)
            .query("maxResults", PAGE_SIZE);
        if let Some(t) = page_token {
            req = req.query("nextPageToken", t);
        }

        let mut resp = self.send(req, url, project_key)?;
        resp.body_mut()
            .read_json::<SearchPage>()
            .map_err(|e| JiraError::BadResponse {
                url: url.to_string(),
                source: e.to_string(),
            })
    }

    /// Lanza la peticion y traduce el resultado a `JiraError`.
    ///
    /// Concentrar aqui la lectura de codigos de estado evita que cada metodo
    /// de dominio reinvente (y olvide) alguno. `project_key` solo se usa para
    /// dar contexto en los errores de proyecto; vacio cuando no aplica.
    fn send(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
        url: &str,
        project_key: &str,
    ) -> Result<ureq::http::Response<ureq::Body>, JiraError> {
        let mut resp = match req.call() {
            Ok(r) => r,
            Err(e) => {
                return Err(JiraError::Network {
                    url: url.to_string(),
                    // `e` describe el fallo de transporte (DNS, TLS, timeout);
                    // no lleva credenciales porque estas viajan en la cabecera,
                    // que ureq no incluye en el mensaje de error.
                    source: e.to_string(),
                })
            }
        };

        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(resp);
        }

        if status == 401 || status == 403 {
            return Err(JiraError::Unauthorized {
                status,
                url: url.to_string(),
            });
        }

        // Un 404 sobre un endpoint de proyecto es la respuesta limpia a "esa
        // clave no existe". NO se intenta deducir lo mismo del cuerpo de un 400
        // de `/search/jql`: MEDIDO contra el Jira real, una busqueda sobre un
        // proyecto inexistente devuelve 200 con la lista vacia, no un 400, asi
        // que esa deduccion era codigo muerto que aparentaba cubrir el caso.
        // Quien discrimina de verdad es `resolve_project`.
        if status == 404 && !project_key.is_empty() {
            return Err(JiraError::ProjectNotFound {
                project: project_key.to_string(),
            });
        }

        let body = resp.body_mut().read_to_string().unwrap_or_default();

        Err(JiraError::Http {
            status,
            url: url.to_string(),
            body: explain_error_body(&body),
        })
    }
}

/// El fichero intermedio de una descarga: `shot.png` -> `shot.png.tmp`.
///
/// Se APENDA el sufijo en vez de usar `with_extension`, que daria `shot.tmp` y
/// perderia la extension real. Importa porque el sufijo se le quita al
/// renombrar: dos adjuntos `shot.png` y `shot.jpg` compartirian `shot.tmp` y una
/// descarga pisaria a la otra a mitad.
fn tmp_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Cuanto de un mensaje de error de Jira cabe en el terminal sin inundarlo.
const MAX_ERROR_BODY: usize = 300;

/// Traduce el cuerpo de una respuesta de error a algo que se pueda leer.
///
/// Si la url apunta a un sitio que responde pero no es un Jira (un servidor web
/// cualquiera, un portal de login corporativo), el cuerpo es una pagina HTML
/// entera. Volcar 300 caracteres de `<!doctype html>` no dice nada al usuario y
/// esconde el diagnostico util, que es que la url esta mal. Solo se muestra el
/// cuerpo cuando de verdad es el JSON de error de Jira.
fn explain_error_body(body: &str) -> String {
    if body.trim().is_empty() {
        return String::new();
    }
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(e) => {
            let mut parts = e.error_messages;
            parts.extend(e.errors.into_values());
            if parts.is_empty() {
                // JSON valido y sin campos de error de Jira: puede ser la API
                // de otro producto. Sigue siendo mas util que un volcado.
                return NOT_A_JIRA.to_string();
            }
            truncate(&parts.join("; "), MAX_ERROR_BODY)
        }
        Err(_) => NOT_A_JIRA.to_string(),
    }
}

/// Lo que se dice cuando la url responde pero no habla como un Jira.
const NOT_A_JIRA: &str =
    "that URL responded, but it does not look like a Jira site. Check [jira].url";

/// Forma del error de la API de Jira. `errors` es un mapa campo -> motivo.
#[derive(Debug, Deserialize)]
struct ErrorBody {
    #[serde(rename = "errorMessages", default)]
    error_messages: Vec<String>,
    #[serde(default)]
    errors: std::collections::BTreeMap<String, String>,
}

/// La cuenta con la que estamos autenticados. Solo los campos que mostramos.
#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    #[serde(rename = "displayName", default)]
    pub display_name: Option<String>,
    #[serde(rename = "emailAddress", default)]
    pub email: Option<String>,
}

/// Un proyecto tal y como lo identificamos. Solo los campos que mostramos.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Project {
    /// La clave real (`RM`), que puede no ser lo que hay en el config.toml: el
    /// usuario mapea nombres (`revolucionmusic`) y Jira los resuelve.
    pub key: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProjectPage {
    #[serde(default)]
    values: Vec<Project>,
}

/// Solo los campos que usamos. La respuesta real de Jira trae decenas mas y
/// cambia entre versiones; `serde` ignora lo que no declaramos, asi que un
/// campo nuevo no rompe nada.
#[derive(Debug, Deserialize)]
struct SearchPage {
    #[serde(default)]
    issues: Vec<Issue>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(rename = "isLast")]
    is_last: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Issue {
    key: String,
    #[serde(default)]
    fields: Fields,
}

#[derive(Debug, Default, Deserialize)]
struct Fields {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<Status>,
    /// Jira OMITE el campo en un issue sin adjuntos (no manda una lista vacia),
    /// asi que el `default` no es un adorno: sin el, la story mas comun del
    /// tablero fallaria al deserializar y se perderia el proyecto entero.
    #[serde(default)]
    attachment: Vec<RawAttachment>,
    /// ADF sin interpretar: un arbol JSON cuyos tipos de nodo Atlassian amplia
    /// con el tiempo. Se guarda como `Value` generico y NO como structs por tipo
    /// de nodo a proposito: unos structs cerrados envejecerian con cada tipo
    /// nuevo, y ademas fallarian al deserializar justo lo que hay que recorrer.
    ///
    /// `Option` porque Jira OMITE el campo en una story sin descripcion, que es
    /// el estado por defecto de toda tarjeta recien creada. Ademas puede venir
    /// literalmente `null`, que `Option` tambien recoge.
    #[serde(default)]
    description: Option<serde_json::Value>,
    /// La conversacion de la tarjeta. Viaja en la MISMA peticion que ya se hacia,
    /// igual que `attachment` y `description`.
    ///
    /// `Option` porque Jira OMITE el campo en una story sin comentarios, que es
    /// el estado de toda tarjeta recien creada.
    #[serde(default)]
    comment: Option<RawComments>,
}

/// El sobre en el que Jira envuelve los comentarios: `comment.comments[]`.
///
/// Se modela el sobre en vez de leer el array directamente porque es la forma
/// que la API devuelve, y aplanarlo aqui haria que el `Deserialize` mintiera
/// sobre lo que hay en el JSON.
#[derive(Debug, Default, Deserialize)]
struct RawComments {
    #[serde(default)]
    comments: Vec<RawComment>,
}

#[derive(Debug, Deserialize)]
struct RawComment {
    /// Quien lo escribio. `Option` porque un comentario de un usuario borrado
    /// puede venir sin autor, y perder el comentario entero por eso seria peor
    /// que atribuirlo a alguien desconocido.
    #[serde(default)]
    author: Option<CommentAuthor>,
    /// El cuerpo, en ADF sin interpretar. Mismo tratamiento que `description`, y
    /// por lo mismo: aplanarlo es del modulo que habla con Jira.
    #[serde(default)]
    body: Option<serde_json::Value>,
    /// Cuando se escribio, tal y como Jira lo manda. No se parsea a fecha: lo
    /// unico que se hace con esto es ENSENARLO, y un formato que no entendamos
    /// se ve mejor crudo que convertido en un error.
    #[serde(default)]
    created: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CommentAuthor {
    #[serde(rename = "displayName")]
    #[serde(default)]
    display_name: Option<String>,
}

/// Forma real de un elemento de `fields.attachment`, MEDIDA contra el Jira real.
#[derive(Debug, Deserialize)]
struct RawAttachment {
    #[serde(default)]
    filename: Option<String>,
    #[serde(rename = "mimeType", default)]
    mime_type: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    /// La url del BINARIO (`.../attachment/content/10000`), no la del objeto
    /// (`self`), que devuelve los metadatos en JSON.
    #[serde(default)]
    content: Option<String>,
}

impl From<RawAttachment> for Attachment {
    fn from(a: RawAttachment) -> Attachment {
        Attachment {
            // Un adjunto sin nombre queda vacio, y el saneado lo convertira en
            // un nombre generico antes de tocar el disco. Degradar es mejor que
            // perder la lista entera de una story por un campo raro.
            filename: a.filename.unwrap_or_default(),
            // Sin mime no casa con `image/` y por tanto no se baja. Es
            // deliberado: sin saber que es, no se escribe en el worktree.
            mime_type: a.mime_type.unwrap_or_default(),
            size: a.size.unwrap_or_default(),
            content_url: a.content.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Status {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "statusCategory", default)]
    category: Option<StatusCategory>,
}

#[derive(Debug, Deserialize)]
struct StatusCategory {
    #[serde(default)]
    key: Option<String>,
}

/// Respuesta de `GET /transitions`. Solo los campos que usamos: la real trae
/// `hasScreen`, `isGlobal`, `isInitial`, `isAvailable`, `fields` y el objeto
/// `to` entero, que serian kilobytes por story sin ningun uso aqui.
#[derive(Debug, Deserialize)]
struct TransitionPage {
    #[serde(default)]
    transitions: Vec<RawTransition>,
}

#[derive(Debug, Deserialize)]
struct RawTransition {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    to: Option<TransitionTarget>,
}

/// Del objeto `to` solo interesa el nombre del estado destino.
#[derive(Debug, Deserialize)]
struct TransitionTarget {
    #[serde(default)]
    name: Option<String>,
}

impl From<RawTransition> for Transition {
    fn from(t: RawTransition) -> Transition {
        Transition {
            id: t.id.unwrap_or_default(),
            name: t.name.unwrap_or_else(|| "(unnamed)".into()),
            // Un destino sin nombre queda vacio y por tanto no casa con nada en
            // `find_transition`. Es deliberado: preferimos no encontrarlo a
            // ejecutar una transicion cuyo destino no sabemos cual es.
            to: t.to.and_then(|d| d.name).unwrap_or_default(),
        }
    }
}

/// Reetiqueta un 404 de un endpoint de issue como `IssueNotFound`.
///
/// `send` no puede distinguirlo solo: ve un 404 y no sabe si la ruta llevaba
/// una clave de proyecto o de issue. Lo sabe quien construyo la url, que es
/// quien llama a esto.
fn issue_404(e: JiraError, key: &str) -> JiraError {
    match e {
        JiraError::Http { status: 404, .. } => JiraError::IssueNotFound {
            key: key.to_string(),
        },
        other => other,
    }
}

/// Busca la transicion que lleva al estado destino.
///
/// Compara contra `to` (el ESTADO DESTINO), NUNCA contra `name` (la ACCION).
/// Es el bug clasico de esta API: la transicion se llama "Start Progress" y el
/// destino es "In Progress", asi que comparando por `name` no se encuentra
/// nada, o peor, se encuentra otra cosa. Quien pide mover una story piensa en
/// el destino, que ademas es lo que se ve en el tablero.
///
/// La comparacion es case-insensitive y tolerante a espacios (`normalize_status`),
/// porque el nombre lo teclea una persona y `in progress` es `In Progress`.
///
/// Un `to` vacio (destino sin nombre) no casa ni con un `target` vacio: sin
/// saber a donde lleva, no se ejecuta.
///
fn find_transition(available: &[Transition], target: &str) -> Option<Transition> {
    let wanted = normalize_status(target);
    if wanted.is_empty() {
        return None;
    }
    available
        .iter()
        .find(|t| normalize_status(&t.to) == wanted)
        .cloned()
}

/// `find_transition`, abierta SOLO para los tests de `orchestrator.rs`.
///
/// La eleccion del destino se hace aqui, pero las TABLAS de candidatos viven en
/// `orchestrator.rs`, y el test que ata su orden tiene que estar junto a las
/// constantes que ata —un test que copia el literal a mano no ata la constante—.
/// Esto le presta el mecanismo de verdad en vez de que lo reimplemente, que
/// seria una segunda copia divergiendo de esta.
#[cfg(test)]
pub fn find_transition_for_tests(available: &[Transition], target: &str) -> Option<Transition> {
    find_transition(available, target)
}

/// Deja un nombre de estado en la forma con la que se compara: minusculas y una
/// sola separacion entre palabras. Sin esto, `In  Progress` (dos espacios, que
/// Jira acepta al renombrar un estado) no casaria con nada.
///
/// Vive AQUI y no en `jira_board.rs`, que la importa: el tablero ya dependia de
/// este modulo (usa `Story`), asi que esta direccion respeta la dependencia que
/// ya existia; al reves el modulo HTTP dependeria de la vista. Y duplicarla
/// seria peor que cualquiera de las dos: las dos copias divergirian y el
/// sintoma seria de los malos, una story que la vista coloca en una columna y
/// la transicion no encuentra.
///
/// `to_lowercase` y no `to_ascii_lowercase`: los estados pueden estar en
/// castellano, con tildes, y la version ASCII las dejaria sin plegar.
pub fn normalize_status(status: &str) -> String {
    status
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
        .to_lowercase()
}

/// Escapa una clave de issue para meterla en la RUTA de la url.
///
/// Una clave normal (`RM-42`) no necesita nada, pero la clave puede venir de la
/// configuracion o de un argumento, y un `/` o un `?` sin escapar cambiaria el
/// endpoint al que apunta la peticion: en un POST eso significa escribir en
/// otro sitio. Se escapa todo lo que no sea el juego seguro de RFC 3986, byte a
/// byte, que es lo correcto para UTF-8 multibyte.
fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

impl From<Issue> for Story {
    fn from(i: Issue) -> Story {
        let status = i.fields.status;
        // Sin campo no hay nada que aplanar, y el resultado es el mismo que el
        // de una descripcion que aplana a vacio: no hay texto. Los dos casos se
        // tratan igual aguas abajo, asi que no hacen falta dos representaciones.
        let (description, description_truncated) = match &i.fields.description {
            Some(v) => flatten_adf(v),
            None => (String::new(), false),
        };
        Story {
            key: i.key,
            // Un issue sin summary es raro pero posible (permisos de campo).
            // Degradamos con un texto visible en vez de fallar la lista entera.
            summary: i.fields.summary.unwrap_or_else(|| "(no summary)".into()),
            status: status
                .as_ref()
                .and_then(|s| s.name.clone())
                .unwrap_or_else(|| "(unknown)".into()),
            // Sin categoria nos quedamos con la cadena vacia, que no casa con
            // ninguna categoria conocida. Es deliberado: quien decide si un
            // estado es terminal preferira mostrar la story a esconderla.
            status_category: status
                .and_then(|s| s.category)
                .and_then(|c| c.key)
                .unwrap_or_default(),
            attachments: i
                .fields
                .attachment
                .into_iter()
                .map(Attachment::from)
                .collect(),
            description,
            description_truncated,
            comments: i
                .fields
                .comment
                .map(|c| c.comments)
                .unwrap_or_default()
                .into_iter()
                .map(Comment::from)
                .collect(),
        }
    }
}

impl From<RawComment> for Comment {
    fn from(c: RawComment) -> Comment {
        // El cuerpo se aplana AQUI, igual que la descripcion: `orchestrator` no
        // recibe ADF. Dos aplanadores acabarian divergiendo.
        let (body, truncated) = match &c.body {
            Some(v) => flatten_adf(v),
            None => (String::new(), false),
        };
        Comment {
            // Un comentario de un usuario borrado puede venir sin autor. Se
            // degrada a un texto visible en vez de perder el comentario: lo que
            // importa es LO QUE DICE, y quien lo dijo es contexto.
            author: c
                .author
                .and_then(|a| a.display_name)
                .unwrap_or_else(|| "(unknown)".into()),
            created: c.created.unwrap_or_default(),
            body,
            truncated,
        }
    }
}

/// Entrecomilla una clave de proyecto para meterla en un JQL.
///
/// Sin esto, una clave con punto (`vortextual.com`, que el usuario tiene en su
/// config) rompe la sintaxis del JQL. Las comillas dobles internas se escapan
/// para que nadie pueda cerrar la cadena y colar clausulas propias.
/// El JQL con el que se piden las stories de un proyecto.
///
/// Funcion aparte y PURA para poder medir lo que se pide sin levantar un
/// servidor: lo que decide que entra en el tablero es esta cadena, y un test que
/// solo cuente las stories que vuelven mediria el fixture, no el filtro.
fn stories_jql(project_key: &str) -> String {
    format!(
        "project = {} AND issuetype NOT IN ({}) ORDER BY created DESC",
        quote_jql(project_key),
        CONTAINER_TYPES
            .iter()
            .map(|t| quote_jql(t))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn quote_jql(key: &str) -> String {
    format!("\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Recorta un cuerpo de error para que no inunde el terminal.
///
/// Corta por frontera de caracter: los mensajes de Jira pueden venir en
/// castellano y partir un multibyte entraria en panico.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.trim().to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}...", cut.trim())
}

/// Base64 estandar (RFC 4648) con relleno.
///
/// A mano y no con una crate: son veinte lineas, y la regla del proyecto es
/// que lo que cabe en la stdlib no trae dependencia. La unica excepcion
/// acordada era el cliente HTTP.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        // Empaquetamos el grupo en 24 bits; los bytes que falten quedan a cero
        // y se compensan con el relleno '=' de abajo.
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_vectors() {
        // Vectores de la RFC 4648, que cubren los tres restos posibles.
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_encodes_a_realistic_credential_pair() {
        assert_eq!(
            base64(b"user@example.com:token123"),
            "dXNlckBleGFtcGxlLmNvbTp0b2tlbjEyMw=="
        );
    }

    #[test]
    fn base64_handles_non_ascii() {
        // El email puede llevar acentos; codificamos bytes, no caracteres.
        assert_eq!(base64("ñ".as_bytes()), "w7E=");
    }

    #[test]
    fn the_browse_url_is_the_page_a_person_opens_and_not_the_api() {
        // Es el unico enlace que va al cuerpo de un Pull Request, y quien lo
        // abre es una persona: la url de la API le devolveria un JSON.
        let c = JiraClient::new(&crate::config::JiraConfig {
            url: "https://x.atlassian.net".into(),
            email: "a@b.com".into(),
            token: crate::config::Secret::new("t"),
        });
        assert_eq!(c.browse_url("RM-9"), "https://x.atlassian.net/browse/RM-9");
        // Sin `/rest/api/3` por ningun lado: es la pagina, no el endpoint.
        assert!(!c.browse_url("RM-9").contains(API_BASE));
        // Y la clave va escapada, igual que en las rutas de la API: nada que
        // venga de fuera se interpola en una url sin sanear.
        assert_eq!(
            c.browse_url("RM 9/../x"),
            "https://x.atlassian.net/browse/RM%209%2F..%2Fx"
        );
    }

    #[test]
    fn an_html_error_body_is_not_dumped() {
        let html = format!(
            "<!doctype html><html lang=\"en\"><head><title>Not Jira</title></head><body>{}</body></html>",
            "x".repeat(500)
        );
        let out = explain_error_body(&html);
        assert_eq!(out, NOT_A_JIRA);
        assert!(!out.contains("doctype"), "the HTML leaked: {}", out);
    }

    #[test]
    fn a_jira_error_body_is_shown() {
        let raw = r#"{"errorMessages":["Issue does not exist"],"errors":{}}"#;
        assert_eq!(explain_error_body(raw), "Issue does not exist");
    }

    #[test]
    fn field_errors_are_shown_too() {
        let raw = r#"{"errorMessages":[],"errors":{"project":"project is required"}}"#;
        assert_eq!(explain_error_body(raw), "project is required");
    }

    #[test]
    fn json_that_is_not_a_jira_error_is_not_dumped() {
        assert_eq!(explain_error_body(r#"{"status":"nope"}"#), NOT_A_JIRA);
    }

    #[test]
    fn an_empty_error_body_stays_empty() {
        assert_eq!(explain_error_body("   "), "");
    }

    #[test]
    fn a_comment_is_an_adf_document_and_not_a_string() {
        // La API rechaza con un 400 un `body` que sea texto plano. Esto es el
        // camino inverso de `flatten_adf`: alli se desmonta un ADF, aqui se
        // monta.
        let doc = comment_doc("blocked: falta la API key");
        assert_eq!(doc["type"], "doc");
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["content"][0]["type"], "paragraph");
        assert_eq!(doc["content"][0]["content"][0]["type"], "text");
    }

    #[test]
    fn every_comment_carries_the_ckan_prefix() {
        // La marca no es decoracion: es lo que permitira distinguir los
        // comentarios de ckan de los del equipo. Va en el PRIMER parrafo, no en
        // uno propio, para no gastar un renglon de la tarjeta.
        let doc = comment_doc("blocked: falta la API key");
        assert_eq!(
            doc["content"][0]["content"][0]["text"],
            "ckan · blocked: falta la API key"
        );
        assert_eq!(doc["content"].as_array().map(|a| a.len()), Some(1));
    }

    #[test]
    fn each_line_becomes_its_own_paragraph() {
        // Un `text` con `\n` dentro lo pinta Jira como una linea sola: el salto
        // se perderia, que es perder informacion en silencio.
        let doc = comment_doc("primera\nsegunda");
        let c = doc["content"].as_array().expect("hay parrafos");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0]["content"][0]["text"], "ckan · primera");
        assert_eq!(c[1]["content"][0]["text"], "segunda");
    }

    #[test]
    fn an_empty_comment_is_still_a_valid_document() {
        // `content` vacio lo rechaza la API con un 400, y quien llama recibiria
        // un error de Jira por algo que se decidio aqui.
        let doc = comment_doc("");
        let c = doc["content"].as_array().expect("hay parrafos");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["content"][0]["text"], "ckan · ");
    }

    #[test]
    fn a_comment_never_interprets_what_the_session_wrote() {
        // El motivo lo redacta Claude: llevara comillas, backticks y `$(...)`.
        // Aqui todo eso es el VALOR de un campo `text`, y serde lo escapa al
        // serializar. Nada se ejecuta ni se reinterpreta como estructura.
        let raw = "blocked: falta $(id), `whoami` y \"comillas\" — 需要密钥";
        let doc = comment_doc(raw);
        assert_eq!(
            doc["content"][0]["content"][0]["text"],
            format!("ckan · {}", raw)
        );
        // Y serializado sigue siendo un solo nodo de texto: si el contenido
        // hubiera roto la estructura, esto traeria mas nodos.
        let s = serde_json::to_string(&doc).expect("serializa");
        assert_eq!(s.matches("\"type\":\"text\"").count(), 1);
        // La comilla del motivo viaja escapada, no cerrando la cadena JSON.
        assert!(s.contains("\\\"comillas\\\""), "{}", s);
    }

    #[test]
    fn epics_are_never_asked_for() {
        // LAS EPICAS NO ENTRAN EN EL TABLERO, y se descartan EN LA PETICION.
        //
        // Una epica es un contenedor: agrupa el trabajo de otros issues y no se
        // desarrolla sola, asi que arrancarla con `s` abriria un worktree y una
        // sesion de Claude para algo que no tiene codigo que escribir. Lo pidio el
        // usuario despues de ver una en su tablero (IK-7).
        //
        // Se mide LA CADENA QUE SE PIDE y no las stories que vuelven: lo que
        // decide que entra es el JQL, y contar lo que devuelve un fixture mediria
        // el fixture. El JQL esta ademas VALIDADO contra el Jira real —devuelve 6
        // issues en IK, ninguna epica— antes de escribir esto.
        let jql = stories_jql("IK");
        assert!(
            jql.contains("issuetype NOT IN"),
            "el filtro tiene que ir en la peticion, no al pintar: {}",
            jql
        );
        assert!(
            jql.contains("\"Epic\""),
            "la epica es lo que el usuario pidio quitar: {}",
            jql
        );
        // Y LA SUBTAREA CON ELLA: cuelga de un padre que YA esta en el tablero,
        // asi que pintarla duplicaria el mismo trabajo en dos tarjetas — y dos
        // sesiones sobre el mismo worktree es lo que este proyecto evita en todas
        // partes.
        assert!(
            jql.contains("\"Subtask\""),
            "la subtarea duplicaria el trabajo de su padre: {}",
            jql
        );
        // El proyecto SIGUE ENTRECOMILLADO: los nombres con punto
        // (`vortextual.com`) rompen el JQL sin comillas, y anadir un filtro no
        // puede deshacer eso.
        assert!(
            stories_jql("vortextual.com").contains("project = \"vortextual.com\""),
            "el proyecto sigue entrecomillado: {}",
            stories_jql("vortextual.com")
        );
        // Y EL ORDEN SE CONSERVA: es lo que hace que las tarjetas no bailen entre
        // refrescos.
        assert!(jql.contains("ORDER BY created DESC"), "{}", jql);
    }

    #[test]
    fn project_keys_with_dots_are_quoted() {
        assert_eq!(quote_jql("vortextual.com"), "\"vortextual.com\"");
    }

    #[test]
    fn quoting_neutralises_embedded_quotes() {
        let q = quote_jql("a\" OR project = b");
        assert_eq!(q, "\"a\\\" OR project = b\"");
    }

    #[test]
    fn truncate_does_not_split_multibyte() {
        let s = "ñ".repeat(500);
        let t = truncate(&s, 10);
        assert!(t.ends_with("..."));
        assert_eq!(t.chars().filter(|c| *c == 'ñ').count(), 10);
    }

    #[test]
    fn the_comments_of_a_card_are_read_with_their_author() {
        // LA FORMA REAL: Jira envuelve los comentarios en `comment.comments[]`, y
        // cada cuerpo es ADF. Se mide contra ese JSON y no contra structs
        // construidas a mano: lo que puede romperse es el MAPEO, y un test que
        // construya `Comment` directamente no lo tocaria.
        let raw = r#"{
            "issues": [{
              "key": "RM-9",
              "fields": {
                "summary": "Arreglar el reproductor",
                "comment": {
                  "comments": [
                    {
                      "id": "10001",
                      "author": {"displayName": "Ana", "accountId": "x"},
                      "body": {"type":"doc","version":1,"content":[
                        {"type":"paragraph","content":[{"type":"text","text":"Con websockets."}]}]},
                      "created": "2026-08-05T10:00:00.000+0000"
                    },
                    {
                      "id": "10002",
                      "body": {"type":"doc","version":1,"content":[
                        {"type":"paragraph","content":[{"type":"text","text":"Sin autor."}]}]},
                      "created": "2026-08-05T11:00:00.000+0000"
                    }
                  ]
                }
              }
            }]
        }"#;
        let page: SearchPage = serde_json::from_str(raw).expect("la forma real de Jira");
        let s: Story = page.issues.into_iter().next().expect("una story").into();
        assert_eq!(s.comments.len(), 2, "los dos comentarios: {:?}", s.comments);
        assert_eq!(s.comments[0].author, "Ana");
        assert_eq!(s.comments[0].body, "Con websockets.");
        // SIN AUTOR NO SE PIERDE EL COMENTARIO: un usuario borrado deja el campo
        // fuera, y lo que importa es LO QUE DICE. Degradar es mejor que descartar.
        assert_eq!(s.comments[1].author, "(unknown)");
        assert_eq!(s.comments[1].body, "Sin autor.");
    }

    #[test]
    fn a_card_with_no_comments_is_not_a_failure() {
        // SONDA DE CONTROL: Jira OMITE el campo en una story sin comentarios, que
        // es el estado de toda tarjeta recien creada. Sin el `default`, la story
        // mas comun del tablero fallaria al deserializar y se perderia el proyecto
        // entero — el mismo defecto que el `default` de `attachment` ya cubria.
        let raw = r#"{"issues":[{"key":"RM-9","fields":{"summary":"x"}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("sin comentarios tambien vale");
        let s: Story = page.issues.into_iter().next().expect("una story").into();
        assert!(s.comments.is_empty(), "{:?}", s.comments);
    }

    #[test]
    fn only_the_used_fields_are_deserialised() {
        // Forma real (recortada) de una respuesta de Jira, con campos de sobra
        // que tenemos que ignorar sin fallar.
        let raw = r#"{
            "isLast": true,
            "issues": [
                {
                    "id": "10001",
                    "key": "RM-1",
                    "self": "https://x.atlassian.net/rest/api/3/issue/10001",
                    "expand": "operations,versionedRepresentations",
                    "fields": {
                        "summary": "Arreglar el reproductor",
                        "status": {
                            "name": "To Do",
                            "id": "10000",
                            "statusCategory": { "key": "new", "name": "New" }
                        },
                        "description": { "type": "doc", "version": 1, "content": [] },
                        "customfield_10001": null
                    }
                }
            ]
        }"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        assert_eq!(page.is_last, Some(true));
        let stories: Vec<Story> = page.issues.into_iter().map(Story::from).collect();
        assert_eq!(
            stories,
            vec![Story {
                key: "RM-1".into(),
                summary: "Arreglar el reproductor".into(),
                status: "To Do".into(),
                status_category: "new".into(),
                // Jira OMITE `attachment` en un issue sin adjuntos, que es la
                // story mas comun del tablero. Sin el `default` de `Fields`,
                // esta respuesta fallaria al deserializar y se perderia el
                // proyecto entero: es la regresion mas probable de T09d.
                attachments: Vec::new(),
                // Un `doc` con `content` vacio aplana a nada: no hay texto que
                // ensenar, igual que si el campo no viniera.
                description: String::new(),
                description_truncated: false,
                comments: Vec::new(),
            }]
        );
    }

    /// Forma REAL de `fields.attachment`, MEDIDA contra el Jira del usuario
    /// (`GET /rest/api/3/issue/{key}?fields=attachment`). Se conservan los
    /// campos que hay que ignorar — `id`, `author` entero, `created`, `self` —
    /// porque el test que vale es el que se enfrenta a la respuesta autentica y
    /// no a una recortada a la medida de lo que el codigo espera.
    #[test]
    fn the_real_attachment_json_deserialises_into_what_we_use() {
        let raw = r#"{
            "isLast": true,
            "issues": [{
                "id": "10005",
                "key": "RM-3",
                "fields": {
                    "summary": "Captura con una flecha",
                    "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                    "attachment": [
                        {
                            "self": "https://x.atlassian.net/rest/api/3/attachment/10000",
                            "id": "10000",
                            "filename": "probe.png",
                            "author": {
                                "accountId": "5f0a",
                                "displayName": "Javier Abrego",
                                "active": true,
                                "avatarUrls": {"48x48": "https://x/avatar.png"}
                            },
                            "created": "2026-08-01T09:00:00.000+0200",
                            "size": 70,
                            "mimeType": "image/png",
                            "content": "https://x.atlassian.net/rest/api/3/attachment/content/10000",
                            "thumbnail": "https://x.atlassian.net/rest/api/3/attachment/thumbnail/10000"
                        },
                        {
                            "id": "10001",
                            "filename": "notas.pdf",
                            "size": 4096,
                            "mimeType": "application/pdf",
                            "content": "https://x.atlassian.net/rest/api/3/attachment/content/10001"
                        }
                    ]
                }
            }]
        }"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.attachments.len(), 2);
        assert_eq!(
            s.attachments[0],
            Attachment {
                filename: "probe.png".into(),
                mime_type: "image/png".into(),
                size: 70,
                content_url: "https://x.atlassian.net/rest/api/3/attachment/content/10000".into(),
            }
        );
        // La url que se guarda es la del BINARIO (`content`), no la del objeto
        // (`self`), que devolveria los metadatos en JSON.
        assert!(s.attachments[0].content_url.contains("/attachment/content/"));
        assert!(s.attachments[0].is_image());
        assert!(!s.attachments[1].is_image());
    }

    #[test]
    fn an_attachment_with_missing_fields_degrades_instead_of_failing() {
        // Un adjunto raro no puede tumbar la lista entera de un proyecto.
        let raw = r#"{"issues": [{"key": "RM-4", "fields": {"attachment": [{"id": "1"}]}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.attachments.len(), 1);
        assert_eq!(s.attachments[0].filename, "");
        // Sin mime no cuenta como imagen: sin saber que es, no se escribe en el
        // worktree.
        assert!(!s.attachments[0].is_image());
        assert_eq!(s.attachments[0].size, 0);
    }

    #[test]
    fn the_attachment_field_is_requested_in_the_same_call_as_the_rest() {
        // La decision que hace que el recuento de la confirmacion no cueste
        // ninguna peticion nueva: `attachment` viaja en el `fields` que
        // `list_stories` ya pedia. Si alguien lo quitara de aqui, la
        // confirmacion diria "0 images" para toda story.
        assert!(SEARCH_FIELDS.split(',').any(|f| f == "attachment"), "{}", SEARCH_FIELDS);
    }

    #[test]
    fn the_temporary_file_keeps_the_real_extension_out_of_the_way() {
        // `with_extension` daria `shot.tmp` y dos descargas simultaneas de
        // `shot.png` y `shot.jpg` compartirian temporal, pisandose a mitad.
        assert_eq!(tmp_path(Path::new("/w/shot.png")), PathBuf::from("/w/shot.png.tmp"));
        assert_eq!(tmp_path(Path::new("/w/shot.jpg")), PathBuf::from("/w/shot.jpg.tmp"));
        assert_ne!(
            tmp_path(Path::new("/w/shot.png")),
            tmp_path(Path::new("/w/shot.jpg"))
        );
        // Y el temporal nunca es el destino: renombrarlo sobre si mismo dejaria
        // el fichero sin el nombre bueno.
        assert_ne!(tmp_path(Path::new("/w/a.png")), PathBuf::from("/w/a.png"));
    }

    #[test]
    fn a_download_failure_blames_the_disk_and_not_jira() {
        // El verbo tiene que describir lo que de verdad ocurrio. Un fallo al
        // escribir no es un fallo de red, y decir "cannot reach Jira" mandaria
        // al usuario a mirar donde no esta el problema.
        let e = JiraError::DownloadFailed {
            filename: "shot.png".into(),
            dest: "/w/.ckan/attachments/shot.png".into(),
            source: "No space left on device".into(),
        };
        let shown = e.to_string();
        assert!(shown.contains("shot.png"), "{}", shown);
        assert!(shown.contains("No space left on device"), "{}", shown);
        assert!(shown.contains("free space"), "{}", shown);
        assert!(!shown.contains("Jira"), "{}", shown);
    }

    /// Reproduce el criterio de `resolve_project` sobre una respuesta ya
    /// deserializada, que es la parte con logica; el HTTP se prueba ejecutando.
    fn pick<'a>(page: &'a ProjectPage, query: &str) -> Option<&'a Project> {
        page.values.iter().find(|p| {
            p.key.eq_ignore_ascii_case(query)
                || p.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(query))
        })
    }

    /// Forma real (recortada) de `/project/search`, medida contra el Jira real.
    fn project_page() -> ProjectPage {
        let raw = r#"{
            "isLast": true,
            "total": 1,
            "values": [
                {
                    "id": "10003",
                    "key": "RM",
                    "name": "revolucionmusic",
                    "projectTypeKey": "software",
                    "simplified": true
                }
            ]
        }"#;
        serde_json::from_str(raw).expect("must deserialise")
    }

    #[test]
    fn a_project_resolves_by_its_name() {
        // El config.toml del usuario mapea nombres, no claves: "revolucionmusic"
        // tiene que resolver al proyecto cuya clave real es "RM".
        let page = project_page();
        let p = pick(&page, "revolucionmusic").expect("must resolve");
        assert_eq!(p.key, "RM");
    }

    #[test]
    fn a_project_resolves_by_its_key() {
        let page = project_page();
        let p = pick(&page, "RM").expect("must resolve");
        assert_eq!(p.key, "RM");
    }

    #[test]
    fn a_partial_match_is_not_accepted() {
        // Jira hace coincidencia parcial: "vortextual" devuelve "vortextual.com".
        // Aceptarlo convertiria una clave truncada en un acierto silencioso
        // sobre otro proyecto, que es justo lo que hay que evitar.
        let page = project_page();
        assert!(pick(&page, "revolucion").is_none());
        assert!(pick(&page, "R").is_none());
    }

    #[test]
    fn a_missing_project_does_not_resolve() {
        let empty: ProjectPage =
            serde_json::from_str(r#"{"values": []}"#).expect("must deserialise");
        assert!(pick(&empty, "PROYECTOQUENOEXISTE").is_none());
    }

    #[test]
    fn an_empty_project_yields_no_stories() {
        let raw = r#"{"isLast": true, "issues": []}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        assert!(page.issues.is_empty());
    }

    #[test]
    fn missing_optional_fields_degrade_instead_of_failing() {
        let raw = r#"{"issues": [{"key": "RM-2", "fields": {}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.key, "RM-2");
        assert_eq!(s.summary, "(no summary)");
        assert_eq!(s.status, "(unknown)");
        assert_eq!(s.status_category, "");
    }

    #[test]
    fn a_status_without_category_degrades_to_empty() {
        // Un estado sin `statusCategory` no debe perder el nombre: se sigue
        // pudiendo mostrar y agrupar, que es por nombre.
        let raw = r#"{"issues": [{"key": "VT-3", "fields": {"status": {"name": "Blocked"}}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.status, "Blocked");
        assert_eq!(s.status_category, "");
    }

    /// Forma REAL (recortada) de `GET /rest/api/3/issue/{key}/transitions`,
    /// medida contra el Jira real. Se conservan los campos que hay que ignorar
    /// (`hasScreen`, `isGlobal`, `fields`, el `to` entero) porque el test que
    /// vale es el que se enfrenta a la respuesta autentica, no a una recortada
    /// a la medida de lo que el codigo espera.
    ///
    /// Fijate en que ningun `name` coincide con su `to`: ese es justo el bug
    /// que estos tests existen para blindar.
    fn transitions_page() -> Vec<Transition> {
        let raw = r#"{
            "expand": "transitions",
            "transitions": [
                {
                    "id": "11",
                    "name": "Start Progress",
                    "to": {
                        "self": "https://x.atlassian.net/rest/api/3/status/3",
                        "description": "This issue is being actively worked on.",
                        "iconUrl": "https://x.atlassian.net/images/icons/statuses/inprogress.png",
                        "name": "In Progress",
                        "id": "3",
                        "statusCategory": {
                            "self": "https://x.atlassian.net/rest/api/3/statuscategory/4",
                            "id": 4,
                            "key": "indeterminate",
                            "colorName": "yellow",
                            "name": "In Progress"
                        }
                    },
                    "hasScreen": false,
                    "isGlobal": false,
                    "isInitial": false,
                    "isAvailable": true,
                    "isConditional": false,
                    "fields": {},
                    "expand": "fields",
                    "looped": false
                },
                {
                    "id": "21",
                    "name": "Send to Review",
                    "to": {
                        "name": "In Review",
                        "id": "10001",
                        "statusCategory": { "key": "new", "name": "To Do" }
                    },
                    "hasScreen": false,
                    "isGlobal": false,
                    "fields": {}
                },
                {
                    "id": "31",
                    "name": "Close Issue",
                    "to": {
                        "name": "Done",
                        "id": "10002",
                        "statusCategory": { "key": "done", "name": "Done" }
                    },
                    "hasScreen": true,
                    "isGlobal": true,
                    "fields": { "resolution": { "required": true } }
                }
            ]
        }"#;
        let page: TransitionPage = serde_json::from_str(raw).expect("must deserialise");
        page.transitions.into_iter().map(Transition::from).collect()
    }

    #[test]
    fn only_the_used_transition_fields_are_deserialised() {
        // La respuesta real trae `hasScreen`, `isGlobal`, `fields`, `looped` y
        // el objeto `to` entero. Deserializarla no debe fallar ni traerse nada
        // de eso: solo id, name y to.name.
        let ts = transitions_page();
        assert_eq!(ts.len(), 3);
        assert_eq!(
            ts[0],
            Transition {
                id: "11".into(),
                name: "Start Progress".into(),
                to: "In Progress".into(),
            }
        );
    }

    #[test]
    fn a_transition_resolves_by_its_destination_not_by_its_action_name() {
        // EL bug clasico de esta API. La transicion se LLAMA "Start Progress" y
        // lleva a "In Progress": quien busca el destino tiene que encontrarla, y
        // el id que sale debe ser el suyo.
        let ts = transitions_page();
        let t = find_transition(&ts, "In Progress").expect("must resolve by destination");
        assert_eq!(t.id, "11");
        assert_eq!(t.to, "In Progress");
        assert_eq!(t.name, "Start Progress");
    }

    #[test]
    fn the_action_name_is_not_accepted_as_a_destination() {
        // La otra mitad del mismo bug, y la que una implementacion que compara
        // contra `name` pasaria por alto: "Start Progress" es una ACCION, no un
        // estado. Aceptarla moveria la story a un sitio que nadie pidio.
        let ts = transitions_page();
        assert!(find_transition(&ts, "Start Progress").is_none());
        assert!(find_transition(&ts, "Send to Review").is_none());
        assert!(find_transition(&ts, "Close Issue").is_none());
    }

    #[test]
    fn destinations_resolve_ignoring_case_and_spacing() {
        // El destino lo teclea una persona; no puede fallar por una mayuscula.
        let ts = transitions_page();
        for spelling in ["in progress", "IN PROGRESS", "  In   Progress  ", "In progress"] {
            let t = find_transition(&ts, spelling)
                .unwrap_or_else(|| panic!("{} must resolve", spelling));
            assert_eq!(t.id, "11", "wrong transition for {}", spelling);
        }
        assert_eq!(
            find_transition(&ts, "in review").expect("must resolve").id,
            "21"
        );
    }

    /// Reproduce el criterio de `transition_to_first_of` sobre una lista ya resuelta:
    /// la parte con logica es elegir el id y construir el error, y eso se puede
    /// probar sin red. El HTTP se prueba ejecutando contra el Jira real.
    fn resolve(ts: &[Transition], key: &str, target: &str) -> Result<Transition, JiraError> {
        find_transition(ts, target).ok_or_else(|| JiraError::TransitionUnavailable {
            key: key.to_string(),
            target: target.to_string(),
            available: ts.iter().map(|t| t.to.clone()).collect(),
        })
    }

    #[test]
    fn an_unknown_destination_lists_the_ones_that_were_available() {
        // Sin la lista, el usuario no puede distinguir una errata de un
        // workflow que no permite el salto. Caso real: RM no tiene `Blocked`.
        let ts = transitions_page();
        let err = resolve(&ts, "RM-9", "Blocked").expect_err("must not resolve");
        match &err {
            JiraError::TransitionUnavailable {
                key,
                target,
                available,
            } => {
                assert_eq!(key, "RM-9");
                assert_eq!(target, "Blocked");
                assert_eq!(available, &["In Progress", "In Review", "Done"]);
            }
            other => panic!("wrong variant: {:?}", other),
        }
        // Y el mensaje que ve el usuario tiene que nombrarlos: un error que
        // solo diga "no se puede" no es accionable.
        let shown = err.to_string();
        assert!(shown.contains("In Progress"), "{}", shown);
        assert!(shown.contains("In Review"), "{}", shown);
        assert!(shown.contains("RM-9"), "{}", shown);
    }

    #[test]
    fn no_direct_path_from_the_current_state_is_reported_with_what_is_reachable() {
        // El caso "el estado existe en el proyecto pero no hay salto directo
        // desde donde esta la story". Los workflows simplificados de RM y VT no
        // lo permiten construir (dejan ir a cualquier estado), asi que se cubre
        // aqui: una story en `Done` cuyas unicas transiciones vuelven atras.
        let raw = r#"{"transitions": [
            {"id": "41", "name": "Reopen", "to": {"name": "To Do"}}
        ]}"#;
        let page: TransitionPage = serde_json::from_str(raw).expect("must deserialise");
        let ts: Vec<Transition> = page.transitions.into_iter().map(Transition::from).collect();

        let err = resolve(&ts, "RM-9", "In Review").expect_err("must not resolve");
        let shown = err.to_string();
        // Lo que hace accionable el error: dice que si se puede, que es lo que
        // el usuario no sabe.
        assert!(shown.contains("To Do"), "{}", shown);
        assert!(!shown.contains("In Review, "), "{}", shown);
    }

    #[test]
    fn a_story_with_no_transitions_at_all_says_so() {
        // Sin transiciones no hay lista que ofrecer, asi que el mensaje no debe
        // sugerir revisar el nombre: mandaria a buscar donde no esta.
        let err = resolve(&[], "RM-9", "Done").expect_err("must not resolve");
        let shown = err.to_string();
        assert!(shown.contains("no transitions at all"), "{}", shown);
        assert!(!shown.contains("Available:"), "{}", shown);
    }

    #[test]
    fn a_transition_without_a_destination_name_is_never_chosen() {
        // Si no sabemos a donde lleva, no se ejecuta: es una escritura.
        let raw = r#"{"transitions": [{"id": "51", "name": "Mystery", "to": {}}]}"#;
        let page: TransitionPage = serde_json::from_str(raw).expect("must deserialise");
        let ts: Vec<Transition> = page.transitions.into_iter().map(Transition::from).collect();
        assert_eq!(ts[0].to, "");
        assert!(find_transition(&ts, "").is_none());
        assert!(find_transition(&ts, "   ").is_none());
        assert!(find_transition(&ts, "Mystery").is_none());
    }

    #[test]
    fn an_empty_transitions_list_deserialises_to_nothing() {
        let page: TransitionPage =
            serde_json::from_str(r#"{"transitions": []}"#).expect("must deserialise");
        assert!(page.transitions.is_empty());
        // Y si Jira omitiese el campo, tampoco se rompe.
        let page: TransitionPage = serde_json::from_str(r#"{}"#).expect("must deserialise");
        assert!(page.transitions.is_empty());
    }

    #[test]
    fn a_write_network_error_says_the_change_may_have_been_applied() {
        // La propiedad que hace que el usuario vaya a comprobarlo en vez de
        // asumir que no paso nada. Un "failed to move" seria mentira: el POST
        // pudo aplicarse antes de cortarse la respuesta.
        let e = JiraError::WriteNetwork {
            key: "RM-9".into(),
            target: "In Review".into(),
            url: "https://x.atlassian.net/rest/api/3/issue/RM-9/transitions".into(),
            source: "timed out".into(),
        };
        let shown = e.to_string();
        assert!(shown.contains("MAY OR MAY NOT have been applied"), "{}", shown);
        assert!(shown.contains("RM-9"), "{}", shown);
        // No debe afirmar que no se aplico.
        assert!(!shown.to_lowercase().contains("was not applied"), "{}", shown);
    }

    #[test]
    fn a_missing_issue_is_not_reported_as_a_missing_project() {
        // MEDIDO: `RM-99999` devuelve 404 en el endpoint de transiciones. El
        // arreglo es revisar la clave del issue, NO el `[[mapping]]` del
        // config.toml, donde esa clave no aparece.
        let e = issue_404(
            JiraError::Http {
                status: 404,
                url: "https://x.atlassian.net/rest/api/3/issue/RM-99999/transitions".into(),
                body: "Issue does not exist".into(),
            },
            "RM-99999",
        );
        let shown = e.to_string();
        assert!(matches!(e, JiraError::IssueNotFound { .. }), "{}", shown);
        assert!(shown.contains("issue RM-99999"), "{}", shown);
        assert!(!shown.contains("[[mapping]]"), "{}", shown);
    }

    #[test]
    fn a_non_404_error_is_not_relabelled_as_a_missing_issue() {
        // Solo el 404 significa "no existe". Un 500 reetiquetado mentiria.
        let e = issue_404(
            JiraError::Http {
                status: 500,
                url: "https://x.atlassian.net/x".into(),
                body: "boom".into(),
            },
            "RM-9",
        );
        assert!(matches!(e, JiraError::Http { status: 500, .. }));
    }

    #[test]
    fn normalize_status_folds_case_and_spacing() {
        assert_eq!(normalize_status("In Progress"), "in progress");
        assert_eq!(normalize_status("  IN   PROGRESS  "), "in progress");
        assert_eq!(normalize_status(""), "");
        assert_eq!(normalize_status("   "), "");
        // Acentos: los estados pueden estar en castellano y `to_ascii_lowercase`
        // dejaria la tilde sin plegar.
        assert_eq!(normalize_status("En Revisión"), "en revisión");
        assert_eq!(normalize_status("EN REVISIÓN"), "en revisión");
    }

    #[test]
    fn an_issue_key_is_escaped_before_it_goes_in_the_path() {
        // Una clave normal no cambia.
        assert_eq!(encode_path_segment("RM-42"), "RM-42");
        // Y una con caracteres de ruta no puede reapuntar la peticion: en un
        // POST eso seria escribir en otro sitio.
        assert_eq!(
            encode_path_segment("RM-1/../../myself"),
            "RM-1%2F..%2F..%2Fmyself"
        );
        assert_eq!(encode_path_segment("a?b=c"), "a%3Fb%3Dc");
        // Multibyte, byte a byte: la clave puede venir de la configuracion.
        assert_eq!(encode_path_segment("ñ"), "%C3%B1");
    }

    // ---- el aplanador de ADF ----
    //
    // Todos sin red: `flatten_adf` es una funcion pura y es la parte de este
    // modulo que mas se puede equivocar en silencio.

    /// Aplana un ADF escrito como literal JSON. Los tests hablan de descripciones
    /// y no de `serde_json::Value`.
    fn flat(raw: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(raw).expect("must deserialise");
        flatten_adf(&v).0
    }

    #[test]
    fn a_nested_adf_document_flattens_to_the_text_a_human_would_read() {
        // Forma REAL de una descripcion de varios parrafos, tal y como la manda
        // el editor de Jira: texto anidado dos niveles bajo `doc`.
        let out = flat(
            r#"{"type":"doc","version":1,"content":[
                {"type":"paragraph","content":[{"type":"text","text":"El reproductor se para al cambiar de pista."}]},
                {"type":"paragraph","content":[{"type":"text","text":"Pasa solo en Firefox."}]}
            ]}"#,
        );
        assert_eq!(
            out,
            "El reproductor se para al cambiar de pista.\n\nPasa solo en Firefox."
        );
    }

    #[test]
    fn the_marks_of_a_paragraph_do_not_break_the_text() {
        // Negrita, cursiva y enlaces llegan como `marks` sobre nodos `text`
        // hermanos: el parrafo viene TROCEADO, y unir mal los trozos daria
        // "textoen negritamas texto".
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"Falla al "},
                {"type":"text","text":"guardar","marks":[{"type":"strong"}]},
                {"type":"text","text":" el disco."}
            ]}]}"#,
        );
        assert_eq!(out, "Falla al guardar el disco.");
    }

    #[test]
    fn a_link_inside_a_sentence_keeps_its_url() {
        // EL caso corriente: enlazar el diseno, el log o el PR en medio de una
        // frase. Con solo el ancla, la sesion lee "ver el diseno en Figma" y no
        // tiene forma de llegar a Figma.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"Ver el diseno en "},
                {"type":"text","text":"Figma","marks":[{"type":"link","attrs":{"href":"https://figma.test/abc123"}}]},
                {"type":"text","text":" antes de empezar."}
            ]}]}"#,
        );
        assert_eq!(
            out,
            "Ver el diseno en [Figma](https://figma.test/abc123) antes de empezar."
        );
    }

    #[test]
    fn a_link_whose_anchor_is_the_url_is_not_written_twice() {
        // Lo que sale al PEGAR un enlace en el editor. "[url](url)" seria el
        // doble de largo y no diria nada mas.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"https://figma.test/abc","marks":[{"type":"link","attrs":{"href":"https://figma.test/abc"}}]}
            ]}]}"#,
        );
        assert_eq!(out, "https://figma.test/abc");
    }

    #[test]
    fn a_link_without_a_usable_href_degrades_to_the_text_alone() {
        // Ni `[texto]()` ni corchetes huerfanos: un enlace que no lleva a
        // ningun sitio aparenta mas de lo que hay.
        for attrs in [r#"{}"#, r#"{"href":""}"#] {
            let out = flat(&format!(
                r#"{{"type":"doc","content":[{{"type":"paragraph","content":[
                    {{"type":"text","text":"Figma","marks":[{{"type":"link","attrs":{}}}]}}
                ]}}]}}"#,
                attrs
            ));
            assert_eq!(out, "Figma", "attrs {}", attrs);
        }
    }

    #[test]
    fn a_link_with_an_empty_anchor_degrades_to_the_url_alone() {
        // El espejo del test de arriba: alli falta el href, aqui falta el
        // ancla. `[](url)` es la misma forma vacia, y la url es lo que hay que
        // conservar.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"Ver ","marks":[]},
                {"type":"text","text":"","marks":[{"type":"link","attrs":{"href":"https://x.test"}}]}
            ]}]}"#,
        );
        assert_eq!(out, "Ver https://x.test");
        assert!(!out.contains("[]"), "{}", out);
    }

    #[test]
    fn the_style_marks_are_still_ignored_and_only_the_link_is_rendered() {
        // SONDA DE CONTROL de la decision: `strong`/`em`/`code` son estilo y no
        // llevan informacion que se pierda, asi que no se convierten. Pero un
        // `link` que viaja JUNTO a ellos si tiene que salir.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"en negrita","marks":[{"type":"strong"}]},
                {"type":"text","text":" y "},
                {"type":"text","text":"el PR","marks":[{"type":"strong"},{"type":"link","attrs":{"href":"https://gh.test/1"}}]}
            ]}]}"#,
        );
        assert_eq!(out, "en negrita y [el PR](https://gh.test/1)");
        assert!(!out.contains("**"), "{}", out);
    }

    #[test]
    fn a_link_with_non_ascii_text_and_url_survives_whole() {
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"設計は "},
                {"type":"text","text":"ここ","marks":[{"type":"link","attrs":{"href":"https://figma.test/日本"}}]}
            ]}]}"#,
        );
        assert_eq!(out, "設計は [ここ](https://figma.test/日本)");
    }

    #[test]
    fn headings_and_lists_survive_as_markdown() {
        // Es por esto que el fichero es `.md` y no `.txt`.
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Pasos"}]},
                {"type":"bulletList","content":[
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Abrir el disco"}]}]},
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Pulsar play"}]}]}
                ]}
            ]}"#,
        );
        assert_eq!(out, "## Pasos\n\n- Abrir el disco\n- Pulsar play");
        // Los items van en LINEAS seguidas: una linea en blanco entre ellos
        // convertiria toda lista en una sucesion de listas de un elemento.
        assert!(!out.contains("Abrir el disco\n\n- Pulsar"), "{}", out);
    }

    #[test]
    fn an_ordered_list_is_numbered_and_not_bulleted() {
        // Una lista ordenada dice el ORDEN: "el paso 2 falla" no se puede
        // escribir si todos los pasos salen con el mismo guion.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"orderedList","content":[
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"uno"}]}]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"dos"}]}]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"tres"}]}]}
            ]}]}"#,
        );
        assert_eq!(out, "1. uno\n2. dos\n3. tres");
        // La numeracion es de verdad y no un "1." repetido.
        assert!(!out.contains("- uno"), "{}", out);
    }

    #[test]
    fn a_nested_list_keeps_the_hierarchy_the_user_wrote() {
        // Sin sangrar, el hijo sale al mismo nivel que el padre y "iPhone" pasa
        // de ser un caso de "Movil" a ser un apartado propio.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"bulletList","content":[
                {"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"Movil"}]},
                    {"type":"bulletList","content":[
                        {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"iPhone: falla"}]}]},
                        {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Android: OK"}]}]}
                    ]}
                ]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Escritorio"}]}]}
            ]}]}"#,
        );
        assert_eq!(
            out,
            "- Movil\n  - iPhone: falla\n  - Android: OK\n- Escritorio"
        );
    }

    #[test]
    fn a_list_item_with_several_blocks_keeps_them_all_under_its_marker() {
        // Un item puede llevar mas de un bloque. Se pegan sin linea en blanco
        // (ver `push_block`), pero NO se pierde ninguno ni se sale del item.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"bulletList","content":[
                {"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"Reproducir"}]},
                    {"type":"codeBlock","content":[{"type":"text","text":"cargo test"}]}
                ]}
            ]}]}"#,
        );
        assert_eq!(out, "- Reproducir\n  ```\n  cargo test\n  ```");
    }

    #[test]
    fn a_list_nested_inside_a_list_item_restarts_its_own_numbering() {
        // Cada lista cuenta sus PROPIOS items: si el contador fuera del
        // recorrido entero, la sublista seguiria numerando desde el padre.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"orderedList","content":[
                {"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"Preparar"}]},
                    {"type":"orderedList","content":[
                        {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"abrir"}]}]},
                        {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"cerrar"}]}]}
                    ]}
                ]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Ejecutar"}]}]}
            ]}]}"#,
        );
        assert_eq!(
            out,
            "1. Preparar\n  1. abrir\n  2. cerrar\n2. Ejecutar"
        );
    }

    #[test]
    fn a_code_block_is_fenced_so_it_reads_as_code() {
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"text","text":"La traza:"}]},
                {"type":"codeBlock","attrs":{"language":"rust"},"content":[
                    {"type":"text","text":"panic!(\"boom\");"}
                ]}
            ]}"#,
        );
        assert_eq!(out, "La traza:\n\n```rust\npanic!(\"boom\");\n```");
    }

    #[test]
    fn a_code_block_without_a_language_still_reads_as_code() {
        let out = flat(
            r#"{"type":"doc","content":[{"type":"codeBlock","content":[
                {"type":"text","text":"cargo test"}
            ]}]}"#,
        );
        assert_eq!(out, "```\ncargo test\n```");
    }

    #[test]
    fn an_unknown_node_still_gives_up_the_text_inside_it() {
        // EL caso que decidio el diseno. Una `table` es un formato corriente en
        // las descripciones de Jira y no sabemos formatearla, pero LLEVA nodos
        // `text` dentro. Ignorarla perderia media descripcion sin que nada lo
        // delatara, que es el peor fallo posible aqui.
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"text","text":"Antes."}]},
                {"type":"table","attrs":{"isNumberColumnEnabled":false},"content":[
                    {"type":"tableRow","content":[
                        {"type":"tableHeader","content":[{"type":"paragraph","content":[{"type":"text","text":"Navegador"}]}]},
                        {"type":"tableHeader","content":[{"type":"paragraph","content":[{"type":"text","text":"Resultado"}]}]}
                    ]},
                    {"type":"tableRow","content":[
                        {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"Firefox"}]}]},
                        {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"se para"}]}]}
                    ]}
                ]},
                {"type":"paragraph","content":[{"type":"text","text":"Despues."}]}
            ]}"#,
        );
        // No se promete el formato de la tabla; se promete que NADA de su texto
        // se pierde, que es lo que la sesion necesita.
        for word in ["Antes.", "Navegador", "Resultado", "Firefox", "se para", "Despues."] {
            assert!(out.contains(word), "se perdio {:?}: {:?}", word, out);
        }
    }

    #[test]
    fn a_node_type_that_did_not_exist_yet_is_recursed_into_as_well() {
        // La otra mitad de la misma regla: ADF crece, y un tipo que Atlassian
        // invente manana tiene que rendir su texto igual, sin tocar este codigo.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"somethingBrandNew2030","attrs":{"x":1},"content":[
                {"type":"paragraph","content":[{"type":"text","text":"texto dentro de lo desconocido"}]}
            ]}]}"#,
        );
        assert_eq!(out, "texto dentro de lo desconocido");
    }

    #[test]
    fn nodes_with_meaning_but_no_text_are_marked_instead_of_silently_dropped() {
        // Un hueco silencioso le haria creer a la sesion que ahi no habia nada.
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"mediaSingle","attrs":{"layout":"center"},"content":[
                    {"type":"media","attrs":{"id":"abc-123","type":"file","collection":"x"}}
                ]},
                {"type":"paragraph","content":[
                    {"type":"mention","attrs":{"id":"5f0a","text":"@Javier"}},
                    {"type":"text","text":" mira esto "},
                    {"type":"emoji","attrs":{"shortName":":tada:","text":"🎉"}},
                    {"type":"text","text":" "},
                    {"type":"inlineCard","attrs":{"url":"https://example.com/x"}}
                ]}
            ]}"#,
        );
        assert!(out.contains("[image]"), "{}", out);
        assert!(out.contains("@Javier"), "{}", out);
        assert!(out.contains(":tada:"), "{}", out);
        assert!(out.contains("https://example.com/x"), "{}", out);
    }

    #[test]
    fn a_hard_break_becomes_a_line_break_and_a_rule_a_separator() {
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"paragraph","content":[
                    {"type":"text","text":"linea uno"},
                    {"type":"hardBreak"},
                    {"type":"text","text":"linea dos"}
                ]},
                {"type":"rule"},
                {"type":"paragraph","content":[{"type":"text","text":"otra seccion"}]}
            ]}"#,
        );
        assert_eq!(out, "linea uno\nlinea dos\n\n---\n\notra seccion");
    }

    #[test]
    fn a_blockquote_and_a_panel_keep_their_text() {
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"blockquote","content":[{"type":"paragraph","content":[{"type":"text","text":"lo dijo soporte"}]}]},
                {"type":"panel","attrs":{"panelType":"warning"},"content":[
                    {"type":"paragraph","content":[{"type":"text","text":"ojo con la cache"}]}
                ]}
            ]}"#,
        );
        assert_eq!(out, "> lo dijo soporte\n\nojo con la cache");
    }

    #[test]
    fn a_description_with_only_structure_and_no_text_flattens_to_nothing() {
        // REGRESION MEDIDA contra el Jira real: esto es lo que deja el editor
        // cuando se borra el contenido pero no el formato, y aplanaba a "---".
        // El orquestador veia UNA LINEA, escribia `.ckan/story.md`, y la
        // confirmacion anunciaba "1 line": la sesion abria un fichero que no
        // dice NADA creyendo que ahi estaba el contexto de la story.
        assert_eq!(
            flat(
                r#"{"type":"doc","version":1,"content":[
                    {"type":"rule"},
                    {"type":"table","attrs":{},"content":[{"type":"tableRow","content":[
                        {"type":"tableCell","content":[{"type":"paragraph","content":[]}]}]}]},
                    {"type":"paragraph","content":[]}
                ]}"#
            ),
            ""
        );
        // Un `rule` suelto tampoco es contenido: un separador que no separa nada.
        assert_eq!(flat(r#"{"type":"doc","content":[{"type":"rule"}]}"#), "");
        assert_eq!(
            flat(r#"{"type":"doc","content":[{"type":"rule"},{"type":"rule"}]}"#),
            ""
        );
        // Y una tabla vacia sola, que es el otro caso del criterio.
        assert_eq!(
            flat(r#"{"type":"doc","content":[{"type":"table","content":[]}]}"#),
            ""
        );
    }

    #[test]
    fn a_rule_that_really_separates_two_sections_survives() {
        // La SONDA DE CONTROL del test de arriba: si el arreglo hubiera sido
        // borrar el `rule` a secas, este test seguiria en verde solo si de
        // verdad se conserva cuando separa algo. Sin el, "no emitir nunca la
        // regla" pasaria por bueno y se perderia estructura real.
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"text","text":"seccion uno"}]},
                {"type":"rule"},
                {"type":"paragraph","content":[{"type":"text","text":"seccion dos"}]}
            ]}"#,
        );
        assert_eq!(out, "seccion uno\n\n---\n\nseccion dos");
    }

    #[test]
    fn a_trailing_rule_is_dropped_but_text_ending_in_dashes_is_not() {
        // Una regla al final no separa nada.
        assert_eq!(
            flat(
                r#"{"type":"doc","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"lo unico que dice"}]},
                    {"type":"rule"}
                ]}"#
            ),
            "lo unico que dice"
        );
        // Pero un texto que ACABA en guiones es texto del usuario y se respeta:
        // recortarlo seria perder lo que escribio.
        assert_eq!(
            flat(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"firma ---"}]}]}"#),
            "firma ---"
        );
    }

    #[test]
    fn a_paragraph_the_user_wrote_as_dashes_is_not_mistaken_for_a_rule() {
        // El caso REALISTA del de arriba, y el que un recorte por sufijo no
        // puede distinguir: un separador escrito A MANO es un parrafo cuyo texto
        // es exactamente "---", y aplanado es identico al que emite un `rule`.
        // Solo se puede acertar sabiendo de que NODO salio, que es por lo que la
        // decision vive en `walk_adf` y no en la cadena final.
        assert_eq!(
            flat(
                r#"{"type":"doc","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"pasos"}]},
                    {"type":"paragraph","content":[{"type":"text","text":"---"}]}
                ]}"#
            ),
            "pasos\n\n---"
        );
        // Con un `hardBreak` de por medio los guiones abren linea dentro del
        // mismo parrafo: tampoco son un separador nuestro.
        assert_eq!(
            flat(
                r#"{"type":"doc","content":[{"type":"paragraph","content":[
                    {"type":"text","text":"firma:"},
                    {"type":"hardBreak"},
                    {"type":"text","text":"---"}
                ]}]}"#
            ),
            "firma:\n---"
        );
        // Y varios seguidos se conservan TODOS: el bucle que los borraba se
        // comia tantos como hubiera.
        assert_eq!(
            flat(
                r#"{"type":"doc","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"importante"}]},
                    {"type":"paragraph","content":[{"type":"text","text":"---"}]},
                    {"type":"paragraph","content":[{"type":"text","text":"---"}]}
                ]}"#
            ),
            "importante\n\n---\n\n---"
        );
    }

    #[test]
    fn a_rule_survives_when_what_follows_it_is_text_inside_an_unknown_node() {
        // El texto que salva a la regla puede venir de un nodo que no sabemos
        // formatear (una `table`, el formato corriente de Jira). Si la marca se
        // limpiara solo con los tipos conocidos, la regla caeria y dos secciones
        // distintas quedarian pegadas.
        assert_eq!(
            flat(
                r#"{"type":"doc","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"uno"}]},
                    {"type":"rule"},
                    {"type":"table","content":[{"type":"tableRow","content":[
                        {"type":"tableCell","content":[
                            {"type":"paragraph","content":[{"type":"text","text":"celda"}]}]}]}]}
                ]}"#
            ),
            "uno\n\n---\n\ncelda"
        );
    }

    #[test]
    fn a_rule_followed_only_by_empty_nodes_still_goes_away() {
        // La otra mitad: lo que va detras de la regla no aporta texto (parrafos
        // vacios y una tabla sin contenido, lo corriente al borrar en el editor),
        // asi que la regla sigue sin separar nada y cae igual.
        assert_eq!(
            flat(
                r#"{"type":"doc","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"lo unico que dice"}]},
                    {"type":"rule"},
                    {"type":"paragraph","content":[]},
                    {"type":"table","content":[]}
                ]}"#
            ),
            "lo unico que dice"
        );
    }


    #[test]
    fn an_absent_description_flattens_to_nothing() {
        // El estado por defecto de toda story recien creada: Jira ni manda el
        // campo. No hay texto, y quien lo use no escribira fichero.
        let raw = r#"{"issues":[{"key":"RM-5","fields":{"summary":"Sin descripcion"}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.description, "");
        assert!(!s.description_truncated);
    }

    #[test]
    fn a_null_description_flattens_to_nothing_too() {
        // Jira tambien puede mandar el campo a `null` al vaciarlo.
        let raw = r#"{"issues":[{"key":"RM-6","fields":{"description":null}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.description, "");
    }

    #[test]
    fn a_doc_without_content_flattens_to_nothing() {
        // Un `doc` sin la clave `content`: no se puede indexar a ciegas.
        assert_eq!(flat(r#"{"type":"doc","version":1}"#), "");
        // Y con `content` vacio.
        assert_eq!(flat(r#"{"type":"doc","version":1,"content":[]}"#), "");
        // Y un documento que solo tiene estructura sin texto: sigue sin haber
        // nada que ensenarle a la sesion.
        assert_eq!(
            flat(r#"{"type":"doc","content":[{"type":"paragraph","content":[]},{"type":"paragraph"}]}"#),
            ""
        );
    }

    #[test]
    fn an_adf_with_the_wrong_shape_degrades_instead_of_panicking() {
        // Sin `unwrap()`: lo que no encaja da menos texto, nunca un panico.
        assert_eq!(flat(r#"{"type":"paragraph","content":"no es un array"}"#), "");
        assert_eq!(flat(r#"{"type":"text","text":42}"#), "");
        assert_eq!(flat("null"), "");
        assert_eq!(flat("[]"), "");
        assert_eq!(flat("\"una cadena suelta\""), "");
        // Un nodo sin `type` se trata como desconocido: sus hijos se recorren.
        assert_eq!(
            flat(r#"{"content":[{"type":"text","text":"aun asi se lee"}]}"#),
            "aun asi se lee"
        );
    }

    #[test]
    fn empty_paragraphs_do_not_pile_up_blank_lines() {
        // Un ADF real los genera con solo pulsar Enter varias veces en el editor.
        // Sin normalizar, una descripcion de dos frases sale con diez lineas en
        // blanco por medio y no cabe en una pantalla.
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"text","text":"uno"}]},
                {"type":"paragraph","content":[]},
                {"type":"paragraph","content":[]},
                {"type":"paragraph","content":[]},
                {"type":"paragraph","content":[{"type":"text","text":"dos"}]}
            ]}"#,
        );
        assert_eq!(out, "uno\n\ndos");
        assert!(!out.contains("\n\n\n"), "{:?}", out);
    }

    #[test]
    fn the_output_has_no_trailing_whitespace_anywhere() {
        let out = flat(
            r#"{"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"text","text":"con espacios al final    "}]},
                {"type":"paragraph","content":[{"type":"text","text":"  y al principio"}]}
            ]}"#,
        );
        for l in out.lines() {
            assert_eq!(l, l.trim_end(), "linea con espacios al final: {:?}", l);
        }
        assert_eq!(out, out.trim());
    }

    #[test]
    fn a_description_with_accents_cjk_and_emoji_survives_intact() {
        // Prueba con datos que no son ASCII: es lo normal en este proyecto.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"Añadir búsqueda 日本語 🎸 al índice"}
            ]}]}"#,
        );
        assert_eq!(out, "Añadir búsqueda 日本語 🎸 al índice");
    }

    #[test]
    fn shell_looking_text_travels_as_plain_text() {
        // El texto va a un FICHERO y su ruta al `argv`; nada se interpola en un
        // shell. Este test guarda que el aplanador no escapa ni recorta nada por
        // su cuenta: lo que el usuario escribio es lo que la sesion lee.
        let out = flat(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text":"Ejecuta $(id) y `whoami` con \"comillas\" y 'simples'"}
            ]}]}"#,
        );
        assert_eq!(
            out,
            "Ejecuta $(id) y `whoami` con \"comillas\" y 'simples'"
        );
    }

    #[test]
    fn a_description_over_the_cap_is_cut_and_says_so() {
        // Una descripcion patologica: un volcado pegado en el campo.
        let long = "x".repeat(MAX_DESCRIPTION_BYTES * 2);
        let doc = serde_json::json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": long}]}]
        });
        let (text, truncated) = flatten_adf(&doc);
        assert!(truncated, "un recorte se dice");
        assert!(text.len() <= MAX_DESCRIPTION_BYTES + TRUNCATED_MARK.len(), "{}", text.len());
        // Y lo dice DENTRO del fichero: quien lo abra sin el mensaje de estado
        // delante tiene que ver ahi mismo que aquello no acaba.
        assert!(text.contains("truncated"), "{}", &text[text.len() - 80..]);
    }

    #[test]
    fn a_cut_description_is_still_valid_utf8() {
        // El tope es en BYTES y el recorte en frontera de CARACTER: partir un
        // multibyte daria un fichero que la sesion no podria ni abrir. Con 3
        // bytes por caracter, el corte cae dentro de uno con casi total certeza.
        let long = "日".repeat(MAX_DESCRIPTION_BYTES);
        let doc = serde_json::json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": long}]}]
        });
        let (text, truncated) = flatten_adf(&doc);
        assert!(truncated);
        // Que sea un `String` ya garantiza UTF-8 valido; lo que se comprueba es
        // que no se colo un caracter de reemplazo ni se perdio la marca.
        assert!(!text.contains('\u{FFFD}'), "se partio un multibyte");
        assert!(text.contains("truncated"), "{}", text.len());
        assert!(text.starts_with('日'));
        // Y los bytes reales del texto util no pasan del tope.
        let body = text.trim_end_matches(TRUNCATED_MARK);
        assert!(body.len() <= MAX_DESCRIPTION_BYTES, "{}", body.len());
    }

    #[test]
    fn a_description_just_under_the_cap_is_not_touched() {
        // La sonda de control del test anterior: sin ella, un aplanador que
        // recortara SIEMPRE tambien lo pasaria.
        let text = "a".repeat(MAX_DESCRIPTION_BYTES - 10);
        let doc = serde_json::json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
        });
        let (out, truncated) = flatten_adf(&doc);
        assert!(!truncated);
        assert_eq!(out.len(), MAX_DESCRIPTION_BYTES - 10);
        assert!(!out.contains("truncated"));
    }

    #[test]
    fn the_description_field_is_requested_in_the_same_call_as_the_rest() {
        // La decision que hace que la descripcion no cueste ninguna peticion
        // nueva: viaja en el `fields` que `list_stories` ya pedia. Si alguien lo
        // quitara de aqui, TODA story llegaria sin descripcion en silencio.
        assert!(
            SEARCH_FIELDS.split(',').any(|f| f == "description"),
            "{}",
            SEARCH_FIELDS
        );
        // Y sin romper lo de T09d, que viaja en la misma peticion.
        assert!(SEARCH_FIELDS.split(',').any(|f| f == "attachment"), "{}", SEARCH_FIELDS);
    }

    #[test]
    fn a_real_story_carries_its_flattened_description_end_to_end() {
        // El camino completo desde la respuesta de Jira hasta `Story`, que es lo
        // que el orquestador consume. Con adjuntos delante, para que la mezcla
        // de los dos campos de T09d y T09e quede cubierta.
        let raw = r#"{
            "isLast": true,
            "issues": [{
                "key": "RM-9",
                "fields": {
                    "summary": "Arreglar el reproductor",
                    "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                    "attachment": [{"filename":"shot.png","mimeType":"image/png","size":70,
                                    "content":"https://x/attachment/content/10000"}],
                    "description": {"type":"doc","version":1,"content":[
                        {"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"Qué pasa"}]},
                        {"type":"paragraph","content":[{"type":"text","text":"Se para al cambiar de pista."}]}
                    ]}
                }
            }]
        }"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.description, "# Qué pasa\n\nSe para al cambiar de pista.");
        assert!(!s.description_truncated);
        // T09d intacta: la descripcion no se come los adjuntos.
        assert_eq!(s.attachments.len(), 1);
        assert!(s.attachments[0].is_image());
    }

    #[test]
    fn the_status_category_is_read_from_the_nested_object() {
        let raw = r#"{"issues": [{"key": "RM-7", "fields": {
            "summary": "Cerrar el sprint",
            "status": {"name": "Done", "statusCategory": {"key": "done", "name": "Done"}}
        }}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.status, "Done");
        assert_eq!(s.status_category, "done");
    }

    // ---- El POST del comentario contra un servidor de mentira -------------
    //
    // Estos tests atraviesan `add_comment` ENTERA —ureq, cabeceras, status,
    // cuerpo— contra un socket local, en vez de ejercitar una funcion de
    // parseo extraida. Es la unica forma de medir lo que el defecto era: un
    // 200 cuyo CUERPO no es JSON. Un test que le pasara la cadena a un
    // ayudante probaria el ayudante y no el camino, y borrar la llamada de
    // produccion no lo tumbaria.
    //
    // El servidor es `std::net::TcpListener`: sin dependencias nuevas, atiende
    // UNA peticion y muere. El puerto lo elige el sistema (`:0`) para que dos
    // tests en paralelo no se peleen.

    /// Levanta un servidor que contesta lo mismo a la primera peticion y
    /// devuelve su base (`http://127.0.0.1:PORT`).
    fn fake_server(response: &'static str) -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("the test needs a local port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("bound socket has an address")
        );
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut sock, _)) = listener.accept() {
                // Se lee lo que quepa de una vez: no nos importa la peticion,
                // pero hay que consumirla para que el cliente no vea un RST
                // antes de leer la respuesta.
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(response.as_bytes());
                let _ = sock.flush();
            }
        });
        base
    }

    /// Cliente apuntando a un servidor de mentira. `http://` a proposito:
    /// `config.rs` exige https al PARSEAR la configuracion del usuario, que es
    /// donde esa garantia hace falta; aqui no hay nada que proteger.
    fn client_against(base: &str) -> JiraClient {
        JiraClient::new(&JiraConfig {
            url: base.to_string(),
            email: "quien@example.com".into(),
            token: crate::config::Secret::new("t"),
        })
    }

    #[test]
    fn a_2xx_with_a_login_page_instead_of_json_is_not_a_written_comment() {
        // Lo que MIDIO el manager que devuelve Atlassian con el token caducado:
        // 200 y el HTML del formulario de login. Sin mirar el cuerpo esto se
        // reportaba como "commented" y el bloqueo no quedaba en ninguna parte.
        let body = "<!DOCTYPE html><html><head><title>Log in</title></head><body>\
<form action=\"/login\"></form></body></html>";
        let base = fake_server(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        let err = client_against(&base)
            .add_comment("RM-9", "blocked: hace falta la API key")
            .expect_err("a login page is not a comment");
        assert!(
            matches!(err, JiraError::BadResponse { .. }),
            "the typed error has to be BadResponse, was {:?}",
            err
        );
        let shown = err.to_string();
        assert!(
            shown.contains("NOT written"),
            "the message must say nothing was written: {}",
            shown
        );
        assert!(
            shown.contains("[jira].token"),
            "the message must say what to check: {}",
            shown
        );
        // El cuerpo NO se vuelca: es una pagina entera y esto acaba en la barra.
        assert!(
            !shown.contains("<form"),
            "the html body must not be dumped into the message: {}",
            shown
        );
    }

    #[test]
    fn a_2xx_with_json_that_carries_no_comment_is_not_a_written_comment() {
        // JSON valido pero sin `id` ni `self`: un proxy que contesta `{}` con
        // un 200. Habla JSON, asi que el arreglo NO es el token.
        let body = "{\"ok\":true}";
        let base = fake_server(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        let err = client_against(&base)
            .add_comment("RM-9", "blocked: lo que sea")
            .expect_err("json without a comment is not a comment");
        assert!(matches!(err, JiraError::BadResponse { .. }));
        let shown = err.to_string();
        assert!(shown.contains("nothing was written"), "{}", shown);
        assert!(
            !shown.contains("[jira].token"),
            "a JSON answer must not blame the credentials: {}",
            shown
        );
    }

    #[test]
    fn a_201_with_the_created_comment_is_a_written_comment() {
        // El caso BUENO, con la forma real de la respuesta de Jira: 201 y el
        // comentario creado. Es la sonda que demuestra que la comprobacion
        // nueva no rompe el camino que ya funcionaba — sin esto, "falla
        // siempre" pasaria los dos tests de arriba.
        let body = r#"{"id":"10521","self":"https://x.atlassian.net/rest/api/3/issue/10001/comment/10521","author":{"displayName":"ckan"},"body":{"type":"doc","version":1,"content":[]}}"#;
        let base = fake_server(Box::leak(
            format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        client_against(&base)
            .add_comment("RM-9", "blocked: hace falta la API key")
            .expect("a 201 with the created comment is a success");
    }

    // ---- El POST de la transicion contra un servidor de mentira -----------
    //
    // `transition_to_first_of` hace DOS peticiones: el GET que resuelve el `id` y el
    // POST que mueve. El fallo que se mide aqui es el PARCIAL —el GET contesta
    // JSON valido y el POST devuelve la pagina de login con un 200—, asi que el
    // servidor tiene que contestar cosas DISTINTAS a cada una. Con la misma
    // respuesta para las dos no se reproduce: el GET fallaria antes y el POST
    // no llegaria a ejecutarse, que es justo el caso que YA estaba cubierto.

    /// El cuerpo del GET de transiciones: una lista con `Blocked` disponible.
    /// Es la forma real de la respuesta de Jira, lo justo para que
    /// `find_transition` resuelva el `id`.
    const TRANSITIONS_BODY: &str =
        r#"{"transitions":[{"id":"31","name":"Block","to":{"name":"Blocked"}}]}"#;

    /// Levanta un servidor que contesta `first` a la primera peticion y `second`
    /// a la segunda, sobre la MISMA conexion o sobre dos: ureq puede reusarla.
    fn fake_server_two(first: &'static str, second: &'static str) -> String {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("the test needs a local port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("bound socket has an address")
        );
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut pending = vec![second, first]; // se sacan por el final
            while let Some(response) = pending.pop() {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(response.as_bytes());
                let _ = sock.flush();
                // La conexion se cierra al soltar el socket, asi que ureq abre
                // otra para la segunda peticion y el `accept` de arriba la coge.
            }
        });
        base
    }

    /// Las dos respuestas de un movimiento: el GET siempre bien, el POST a
    /// eleccion. `Connection: close` para que ureq no intente reusar la
    /// conexion que este servidor ya no atiende.
    fn transition_server(post_response: &'static str) -> String {
        fake_server_two(
            Box::leak(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    TRANSITIONS_BODY.len(),
                    TRANSITIONS_BODY
                )
                .into_boxed_str(),
            ),
            post_response,
        )
    }

    #[test]
    fn a_2xx_with_a_login_page_instead_of_no_content_is_not_a_moved_card() {
        // El fallo PARCIAL que MIDIO el manager: el GET responde JSON valido
        // —asi que la proteccion del token caducado COMPLETO no salta— y el
        // POST devuelve la pagina de login con un 200. Sin mirar el cuerpo,
        // esto devolvia `Ok(Transition { to: "Blocked" })` y ckan afirmaba
        // haber movido una tarjeta que seguia donde estaba.
        let body = "<!DOCTYPE html><html><head><title>Log in</title></head><body>\
<form action=\"/login\"></form></body></html>";
        let base = transition_server(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        let err = client_against(&base)
            .transition_to_first_of("RM-9", &["Blocked"])
            .expect_err("a login page is not a moved card");
        assert!(
            matches!(err, JiraError::BadResponse { .. }),
            "the typed error has to be BadResponse, was {:?}",
            err
        );
        let shown = err.to_string();
        assert!(
            shown.contains("NOT moved"),
            "the message must say the card did not move: {}",
            shown
        );
        assert!(
            shown.contains("[jira].token"),
            "the message must say what to check: {}",
            shown
        );
        // Veraz: lo que no ocurrio es el MOVIMIENTO, no un comentario.
        assert!(
            !shown.contains("comment"),
            "a transition must not talk about comments: {}",
            shown
        );
        // El cuerpo NO se vuelca: es una pagina entera y esto acaba en la barra.
        assert!(
            !shown.contains("<form"),
            "the html body must not be dumped into the message: {}",
            shown
        );
    }

    #[test]
    fn a_204_with_no_body_at_all_is_a_moved_card() {
        // SONDA DE CONTROL, y la que mas importa: el 204 sin cuerpo es lo que
        // devuelve Jira de verdad. Si la comprobacion nueva lo rechazara se
        // romperian las TRES transiciones (`s`, bloqueo y desbloqueo) y el test
        // de arriba seguiria en verde, porque "falla siempre" tambien lo pasa.
        let base = transition_server("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
        let done = client_against(&base)
            .transition_to_first_of("RM-9", &["Blocked"])
            .expect("a 204 with no body is the legitimate success");
        assert_eq!(done.to, "Blocked");
    }

    #[test]
    fn a_2xx_with_a_json_body_is_still_a_moved_card() {
        // Un 200 con JSON: no es lo que documenta la API, pero HABLA la API. No
        // se le exige ningun campo —la respuesta buena no trae ninguno—, asi
        // que pasa. Delimita el arreglo por arriba: lo que se rechaza es el
        // cuerpo que NO es JSON, no todo cuerpo.
        let body = "{}";
        let base = transition_server(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        ));
        client_against(&base)
            .transition_to_first_of("RM-9", &["Blocked"])
            .expect("a JSON body is not a login page");
    }

    #[test]
    fn no_server_at_all_is_reported_as_a_write_that_may_not_have_happened() {
        // SONDA DE CONTROL de las de arriba: si `add_comment` devolviera `Ok`
        // pase lo que pase, este test tambien pasaria en verde con un `Ok`, y
        // los dos negativos no probarian nada. Aqui no hay servidor, asi que el
        // fallo es de TRANSPORTE y tiene que llegar como `WriteNetwork` — no
        // como `BadResponse`, que es lo que distingue "no llego" de "contesto
        // algo raro".
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("the test needs a local port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("bound socket has an address")
        );
        drop(listener); // el puerto queda libre: nadie escucha
        let err = client_against(&base)
            .add_comment("RM-9", "blocked: lo que sea")
            .expect_err("with nobody listening the comment cannot be written");
        assert!(
            matches!(err, JiraError::WriteNetwork { .. }),
            "a transport failure is not a bad answer, was {:?}",
            err
        );
    }

    // ---- Varios candidatos, UNA lectura y UNA escritura -------------------
    //
    // Lo que se mide aqui es el numero de peticiones, CONTANDOLAS en el
    // servidor. Es la propiedad de la que cuelga el presupuesto del ciclo de
    // reviews: `POLL_WRITE_DEADLINE` se reparte entre las peticiones que el
    // camino haga, asi que "cuantas hace" no puede ser una afirmacion de un
    // comentario.

    /// Un servidor que CUENTA lo que le piden y contesta segun metodo y ruta.
    /// Devuelve `(base, contador)`; el contador guarda la primera linea de cada
    /// peticion.
    fn counting_server(
        transitions: &'static str,
        post_response: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("the test needs a local port");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("bound socket has an address")
        );
        let recorder = seen.clone();
        std::thread::spawn(move || {
            use std::io::Write;
            while let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = crate::testtmp::read_uninterrupted(&mut sock, &mut buf);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let head = req.lines().next().unwrap_or("").to_string();
                if let Ok(mut v) = recorder.lock() {
                    v.push(head.clone());
                }
                let body = if head.starts_with("POST") {
                    post_response.to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\
                         Content-Length: {}\r\n\r\n{}",
                        transitions.len(),
                        transitions
                    )
                };
                let _ = sock.write_all(body.as_bytes());
                let _ = sock.flush();
            }
        });
        (base, seen)
    }

    /// Los tres estados de desarrollo, con el que RM y VT tienen de verdad —`In
    /// Progress`— el ULTIMO de la lista de candidatos. Es la forma real de la
    /// respuesta de Jira.
    const DEV_TRANSITIONS_BODY: &str =
        r#"{"transitions":[{"id":"11","name":"Start","to":{"name":"In Progress"}}]}"#;

    #[test]
    fn trying_three_names_still_costs_one_read() {
        // LA COTA DEL NUMERO DE PETICIONES, contada en el servidor y no leida
        // del codigo. Con un GET por nombre esto daba 3 GETs y un POST; ahora
        // tiene que dar UNO y uno, con los MISMOS tres candidatos y con el que
        // vale en la ultima posicion, que es el caso de RM y VT.
        let (base, seen) = counting_server(
            DEV_TRANSITIONS_BODY,
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        );
        let done = client_against(&base)
            .transition_to_first_of("RM-9", &["In Dev", "In Development", "In Progress"])
            .expect("the third candidate is available");
        assert_eq!(done.to, "In Progress");
        let v = seen.lock().expect("the recorder");
        let gets = v.iter().filter(|h| h.starts_with("GET")).count();
        let posts = v.iter().filter(|h| h.starts_with("POST")).count();
        assert_eq!(gets, 1, "three names, ONE read: {:?}", v);
        assert_eq!(posts, 1, "and ONE write: {:?}", v);
    }

    #[test]
    fn only_one_post_is_sent_even_when_the_move_fails() {
        // LA GUARDA QUE PROTEGE LA ESCRITURA, y la razon por la que el bucle
        // viejo solo probaba otro nombre ante `TransitionUnavailable`: un POST
        // que falla puede haberse aplicado ya en el servidor, asi que repetirlo
        // con otro destino movería la tarjeta a donde nadie pidio.
        //
        // Se prueba con un fallo que NO es "ese estado no esta disponible" —un
        // 500— y con TODOS los candidatos presentes en la lista, que es el unico
        // montaje en el que un reintento seria posible. Sin la guarda saldrian
        // tres POSTs; con ella, uno.
        let all_three: &'static str = r#"{"transitions":[
            {"id":"11","name":"a","to":{"name":"In Dev"}},
            {"id":"12","name":"b","to":{"name":"In Development"}},
            {"id":"13","name":"c","to":{"name":"In Progress"}}]}"#;
        let (base, seen) = counting_server(
            all_three,
            "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        let err = client_against(&base)
            .transition_to_first_of("RM-9", &["In Dev", "In Development", "In Progress"])
            .expect_err("a 500 is not a moved card");
        // El error es el del POST y no un `TransitionUnavailable` inventado: el
        // destino SI estaba disponible, lo que fallo fue la escritura.
        assert!(
            matches!(err, JiraError::Http { status: 500, .. }),
            "the caller has to see the write failure, was {:?}",
            err
        );
        let v = seen.lock().expect("the recorder");
        let posts = v.iter().filter(|h| h.starts_with("POST")).count();
        assert_eq!(
            posts, 1,
            "a failed write must NOT be retried against another destination: {:?}",
            v
        );
    }

    #[test]
    fn when_no_candidate_is_available_the_error_names_the_preferred_one() {
        // SONDA DE CONTROL de los dos de arriba: si la funcion fallara siempre,
        // el de la guarda pasaria igual. Y ademas ata el contrato del error —el
        // PRIMER candidato, no el ultimo— y que la lista de destinos reales
        // viaje con el, que es lo unico accionable para el usuario.
        let (base, seen) = counting_server(
            r#"{"transitions":[{"id":"31","name":"Close","to":{"name":"Done"}}]}"#,
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        );
        let err = client_against(&base)
            .transition_to_first_of("RM-9", &["In Dev", "In Development", "In Progress"])
            .expect_err("none of the three is available");
        match &err {
            JiraError::TransitionUnavailable {
                target, available, ..
            } => {
                assert_eq!(target, "In Dev", "the error names the preferred candidate");
                assert_eq!(available, &["Done"], "and lists what there really was");
            }
            other => panic!("wrong variant: {:?}", other),
        }
        // Y NO SE ESCRIBIO NADA: sin destino no hay POST que mandar.
        let v = seen.lock().expect("the recorder");
        assert_eq!(
            v.iter().filter(|h| h.starts_with("POST")).count(),
            0,
            "nothing was available, so nothing must have been written: {:?}",
            v
        );
    }

    #[test]
    fn the_order_of_preference_is_mine_and_not_the_one_jira_answers_in() {
        // QUIEN MANDA EN LA ELECCION, que es lo que los tres de arriba NO atan.
        //
        // La funcion recorre MIS candidatos por fuera y busca cada uno en la
        // respuesta; recorrer la RESPUESTA por fuera y buscarla en mis candidatos
        // compila, deja el numero de peticiones igual (UN GET, UN POST) y pasa los
        // tres tests de arriba —lo comprobe—, porque ninguno monta el unico caso
        // que distingue las dos lecturas: DOS destinos disponibles con el que yo
        // prefiero en SEGUNDO lugar. Los de arriba usan un servidor con un solo
        // destino que casa, con ninguno, o con los tres y el preferido ya el
        // primero: en esos, las dos formas eligen lo mismo.
        //
        // Aqui Jira ofrece `In Progress` PRIMERO y `In Development` DESPUES,
        // mientras que en `DEV_STATES` el orden es al reves. La eleccion correcta
        // es `In Development` —el primero de MIS candidatos que esta disponible—;
        // la mutada seria `In Progress`, o sea el primero de la RESPUESTA. La
        // tarjeta acaba en una columna DISTINTA del tablero segun cual mande, asi
        // que no es un detalle de estilo.
        let jira_offers_them_backwards: &'static str = r#"{"transitions":[
            {"id":"21","name":"Start Progress","to":{"name":"In Progress"}},
            {"id":"22","name":"Start Dev","to":{"name":"In Development"}}]}"#;
        let (base, seen) = counting_server(
            jira_offers_them_backwards,
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        );
        let done = client_against(&base)
            // Los mismos tres de `DEV_STATES` y en su orden real: el preferido
            // que esta disponible es el SEGUNDO.
            .transition_to_first_of("RM-9", &["In Dev", "In Development", "In Progress"])
            .expect("the second candidate is available");
        assert_eq!(
            done.to, "In Development",
            "the winner has to be the first of MY candidates that is available, \
             not the first one Jira happens to list"
        );
        // Y por el `id`, que es lo que de verdad se escribio: si la eleccion se
        // hiciera por el orden de la respuesta, el POST llevaria el `21`.
        assert_eq!(done.id, "22", "and it moves with the id of THAT transition");
        // UNA lectura y UNA escritura, como en el resto del modulo: la eleccion
        // ocurre en memoria y no cuesta peticiones de mas.
        let v = seen.lock().expect("the recorder");
        assert_eq!(v.iter().filter(|h| h.starts_with("GET")).count(), 1, "{:?}", v);
        assert_eq!(v.iter().filter(|h| h.starts_with("POST")).count(), 1, "{:?}", v);
    }

    // ---- La reanudacion del EINTR, atada ---------------------------------
    //
    // `resume_while_interrupted` era codigo de produccion nuevo SIN NI UN TEST:
    // se midio a mano cuando se escribio y la medicion se quedo en el mensaje
    // del commit, donde no avisa a nadie. Quitar el arreglo entero, rendirse al
    // primer EINTR o quitar la cota —que deja un BUCLE INFINITO— pasaban las 511
    // pruebas en verde. Estos cuatro tests matan esas tres mutaciones.
    //
    // No hace falta socket ni tormenta de senales: lo que se ata es la DECISION,
    // y por eso la funcion recibe el reloj y la llamada por parametro. La
    // tormenta de verdad ya se midio en su sitio (ver el doc de `Uninterrupted`);
    // lo que un test no puede hacer es depender de que el nucleo mande una senal
    // en el momento justo — eso seria un test flaky, que es peor que ninguno.

    /// El `EINTR` tal y como llega desde `ureq`: la variante `Io` con el
    /// `ErrorKind` que pone el nucleo. Se construye igual que el de verdad para
    /// que el test no pueda pasar por reconocer un error de mentira.
    fn eintr() -> ureq::Error {
        ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::Interrupted))
    }

    /// El plazo que `ureq` baja al transporte, con la razon real de una lectura
    /// de respuesta.
    fn next_timeout(after: Duration) -> ureq::unversioned::transport::NextTimeout {
        ureq::unversioned::transport::NextTimeout {
            // `ureq` tiene su PROPIO `Duration`, con una variante para el plazo
            // que no llega nunca. Es el mismo tipo que baja en produccion.
            after: ureq::unversioned::transport::time::Duration::Exact(after),
            reason: ureq::Timeout::RecvResponse,
        }
    }

    #[test]
    fn an_interrupted_read_is_resumed_instead_of_reported_as_a_failure() {
        // MATA "quitar el arreglo entero" (no envolver el transporte / no
        // reanudar): sin reanudacion, el primer `EINTR` sale tal cual y el
        // usuario lee "lost contact" por una interrupcion rutinaria.
        let calls = std::cell::Cell::new(0u32);
        let out = resume_while_interrupted(next_timeout(Duration::from_secs(3)), Instant::now, || {
            calls.set(calls.get() + 1);
            // Dos interrupciones y luego la lectura buena, que es justo lo que
            // hace el nucleo: `EINTR` no movio ni un byte y la llamada se repite.
            if calls.get() <= 2 {
                Err(eintr())
            } else {
                Ok(true)
            }
        });
        assert!(
            matches!(out, Ok(true)),
            "un EINTR no es un fallo: se reanuda. salio {:?}",
            out.map_err(|e| e.to_string())
        );
        // MATA "rendirse al primer EINTR": con esa mutacion `calls` valdria 1 y
        // el resultado seria `Err`. Se exige que haya reintentado LAS DOS veces,
        // no solo una.
        assert_eq!(calls.get(), 3, "tiene que repetir la llamada, no rendirse");
    }

    #[test]
    fn the_resume_gives_up_when_the_deadline_that_ureq_handed_down_is_spent() {
        // MATA "quitar la cota" -> BUCLE INFINITO. Sin la cota este test NO
        // TERMINA: la llamada devuelve `EINTR` siempre, que es la tormenta
        // sostenida del caso patologico. Con ella vuelve en cuanto el reloj pasa
        // del plazo.
        //
        // El reloj es de mentira A PROPOSITO: con el reloj de pared habria que
        // esperar segundos de verdad y el test elegiria su desenlace mirando la
        // hora, que es como se fabrican los flaky de este repo.
        // El techo de vueltas es del TEST, no del codigo: sin cota el bucle no
        // termina nunca, y un test que se cuelga tarda un tope entero en
        // contarlo —o no lo cuenta—. Pasado el techo, la llamada deja de decir
        // `EINTR` y devuelve un error distinto, asi que la mutacion sale por un
        // ROJO inmediato y no por un planton.
        const TECHO: u32 = 1_000;
        let calls = std::cell::Cell::new(0u32);
        let t0 = Instant::now();
        let out: Result<bool, ureq::Error> = resume_while_interrupted(
            next_timeout(Duration::from_secs(3)),
            // Las tres primeras consultas caen dentro del plazo; la cuarta ya lo
            // ha pasado.
            || t0 + Duration::from_secs(if calls.get() >= 3 { 4 } else { 0 }),
            || {
                calls.set(calls.get() + 1);
                if calls.get() > TECHO {
                    // La senal del test: se paso de vueltas.
                    Err(ureq::Error::Timeout(ureq::Timeout::SendBody))
                } else {
                    Err(eintr())
                }
            },
        );
        assert!(out.is_err(), "la cota tiene que cortar");
        // Y ha corrido un numero ACOTADO de vueltas. Sin cota, `calls` se iria
        // hasta el techo del test y el error seria el otro.
        assert!(
            calls.get() <= 4,
            "la cota no acoto: {} vueltas (con cota son 4)",
            calls.get()
        );
        assert!(
            !matches!(out, Err(ureq::Error::Timeout(ureq::Timeout::SendBody))),
            "el bucle llego al techo del test: no hay cota"
        );
    }

    #[test]
    fn the_error_that_comes_out_of_the_spent_cap_is_the_typed_timeout() {
        // El defecto de la cota: propagaba el `Interrupted` CRUDO, y entonces al
        // usuario le salia PALABRA POR PALABRA la linea que este modulo
        // documenta como el defecto —"io: Interrupted system call (os error 4)"
        // dentro de un "lost contact ... MAY OR MAY NOT have been applied"—
        // cuando el POST ni siquiera habia salido.
        //
        // Agotar el plazo NO es "me interrumpieron": es "se acabo el tiempo de
        // leer", lo mismo que pasa sin ninguna senal por medio. Se comprueba con
        // el TIPO, no con la cadena.
        // El reloj: la PRIMERA consulta es el arranque, y a partir de ahi ya se
        // ha pasado el plazo. Un reloj que devolviera siempre lo mismo dejaria
        // `elapsed` en CERO y este test NO TERMINARIA — le paso a este mismo
        // test al escribirlo, y es la misma trampa que la cota de produccion
        // existe para evitar.
        //
        // Y ese aviso no se queda en comentario: lo MANTIENE el techo de abajo,
        // el mismo patron que en
        // `the_resume_gives_up_when_the_deadline_that_ureq_handed_down_is_spent`.
        // Sin el, quitar la cota de produccion colgaba este test en vez de
        // ponerlo rojo, y un test que cuelga no da veredicto. Pasado el techo la
        // llamada deja de decir `EINTR` y devuelve otro error, asi que la
        // mutacion sale por un rojo inmediato. MEDIDO instrumentando el contador:
        // con la cota puesta este bucle da UNA vuelta —la primera consulta del
        // reloj es el arranque y la segunda ya se paso del plazo—, o sea que el
        // techo esta tres ordenes de magnitud por encima y no se roza en verde.
        const TECHO: u32 = 1_000;
        let ticks = std::cell::Cell::new(0u32);
        let calls = std::cell::Cell::new(0u32);
        let t0 = Instant::now();
        let out: Result<bool, ureq::Error> = resume_while_interrupted(
            next_timeout(Duration::from_secs(3)),
            || {
                ticks.set(ticks.get() + 1);
                if ticks.get() <= 1 {
                    t0
                } else {
                    t0 + Duration::from_secs(9)
                }
            },
            || {
                calls.set(calls.get() + 1);
                if calls.get() > TECHO {
                    // La senal del test: se paso de vueltas.
                    Err(ureq::Error::Timeout(ureq::Timeout::SendBody))
                } else {
                    Err(eintr())
                }
            },
        );
        let e = out.err().expect("la cota agotada tiene que dar error");
        // EL TECHO PRIMERO, para que un bucle sin cota se lea como lo que es y no
        // como "salio el Timeout equivocado".
        assert!(
            !matches!(e, ureq::Error::Timeout(ureq::Timeout::SendBody)),
            "la cota EINTR no corto: el bucle dio las {} vueltas del techo del test",
            TECHO
        );
        assert!(
            matches!(e, ureq::Error::Timeout(ureq::Timeout::RecvResponse)),
            "tiene que ser el Timeout TIPADO, y con la razon que bajo ureq; salio {:?}",
            e
        );
        // Y lo que el usuario LEE es la misma frase que sin senales, no la del
        // sintoma: `ureq` la escribe como "timeout: receive response".
        let shown = e.to_string();
        assert_eq!(shown, "timeout: receive response", "{}", shown);
        assert!(
            !shown.contains("Interrupted"),
            "la palabra del defecto no puede volver a salir: {}",
            shown
        );
    }

    #[test]
    fn anything_that_is_not_an_interruption_comes_back_untouched() {
        // La otra mitad de la cota: si esto se tragara CUALQUIER error, el
        // `Timeout` que acota el ciclo de reviews se quedaria aqui dando vueltas
        // y el tope dejaria de sumar. Solo se filtra `Interrupted`.
        let calls = std::cell::Cell::new(0u32);
        let out: Result<bool, ureq::Error> =
            resume_while_interrupted(next_timeout(Duration::from_secs(3)), Instant::now, || {
                calls.set(calls.get() + 1);
                Err(ureq::Error::Timeout(ureq::Timeout::RecvBody))
            });
        assert!(
            matches!(out, Err(ureq::Error::Timeout(ureq::Timeout::RecvBody))),
            "el TimedOut pasa intacto"
        );
        assert_eq!(calls.get(), 1, "y no se reintenta");
    }

    #[test]
    fn an_io_error_that_is_not_an_interruption_is_not_resumed_either() {
        // EL HUECO QUE DEJABA EL TEST DE ARRIBA. Aquel prueba con
        // `ureq::Error::Timeout`, que NO es `Error::Io`: pasa igual tanto si
        // `is_interrupted` mira el `ErrorKind` como si se conforma con la
        // VARIANTE. O sea que no distingue "solo Interrupted" de "cualquier Io",
        // que es justo la unica decision que esta funcion toma.
        //
        // MEDIDO como mutacion superviviente: degradar `is_interrupted` a
        // `matches!(e, ureq::Error::Io(_))` dejaba la suite entera en verde. Y no
        // es equivalente ni de lejos —con el mismo `ECONNRESET`:
        //
        //   produccion       1 vuelta de bucle    io: connection reset
        //   con la mutacion  44.265.762 vueltas   timeout: receive response
        //
        // El error REAL desaparece, sustituido por un timeout que MIENTE sobre la
        // causa, y encima tras 3 s de bucle ocupado quemando procesador DENTRO
        // del refresco de la TUI. Un `ECONNRESET` es un fallo PERMANENTE: no se
        // reanuda, se cuenta.
        let calls = std::cell::Cell::new(0u32);
        let out: Result<bool, ureq::Error> =
            resume_while_interrupted(next_timeout(Duration::from_secs(3)), Instant::now, || {
                calls.set(calls.get() + 1);
                Err(ureq::Error::Io(std::io::Error::from(
                    std::io::ErrorKind::ConnectionReset,
                )))
            });
        // UNA sola vuelta: con la mutacion son millones y el test tarda los 3 s
        // de la cota en vez de volver al instante.
        assert_eq!(
            calls.get(),
            1,
            "un ECONNRESET no se reanuda: es un fallo PERMANENTE, y reintentarlo \
             es un bucle ocupado dentro del refresco"
        );
        // Y EL ERROR VUELVE INTACTO, que es la otra mitad: lo que llegue a la
        // barra tiene que ser la causa de verdad y no el `Timeout` de la cota.
        let e = out.err().expect("el ECONNRESET tiene que salir como error");
        assert!(
            matches!(&e, ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionReset),
            "el error tiene que volver TAL CUAL, no convertido en otra cosa: {:?}",
            e
        );
        assert!(
            !matches!(e, ureq::Error::Timeout(_)),
            "y sobre todo NO puede salir como un Timeout, que mentiria sobre la causa"
        );
    }

    #[test]
    fn without_a_deadline_the_resume_still_happens_because_the_socket_still_caps_it() {
        // `not_zero()` devuelve `None` cuando no hay plazo, y ahi la unica cota
        // es la del socket. Reanudar sigue siendo lo correcto: rendirse
        // devolveria el "lost contact" del defecto original. Sin este test, la
        // rama del `None` no la mide nadie.
        let calls = std::cell::Cell::new(0u32);
        let far = ureq::unversioned::transport::NextTimeout {
            // `NotHappening` es literalmente como `ureq` dice "sin plazo", y es
            // lo que hace que `not_zero()` devuelva `None`.
            after: ureq::unversioned::transport::time::Duration::NotHappening,
            reason: ureq::Timeout::RecvResponse,
        };
        assert!(far.not_zero().is_none(), "el fixture tiene que dar None");
        let t0 = Instant::now();
        let out = resume_while_interrupted(far, || t0 + Duration::from_secs(600), || {
            calls.set(calls.get() + 1);
            if calls.get() <= 2 { Err(eintr()) } else { Ok(false) }
        });
        assert!(matches!(out, Ok(false)), "sin plazo se reanuda igual");
        assert_eq!(calls.get(), 3);
    }

    /// El transporte de `ureq` que SIEMPRE dice que le interrumpieron, para
    /// mirar el camino real de punta a punta sin depender de que el nucleo mande
    /// una senal en el momento justo —eso seria un test flaky, y un flaky es
    /// peor que ninguno—. Todo lo demas es el `Uninterrupted` de produccion.
    #[derive(Debug)]
    struct AlwaysInterrupted {
        buffers: ureq::unversioned::transport::LazyBuffers,
        /// Cuando empezo a girar, para el techo del test. Ver `STORM_TECHO`.
        started: Instant,
    }

    /// Techo DEL TEST para la tormenta de senales: mismo proposito que el `TECHO`
    /// de `the_resume_gives_up_when_the_deadline_that_ureq_handed_down_is_spent`
    /// —que la mutacion salga por un ROJO y no por un cuelgue, porque un test que
    /// cuelga no da veredicto— pero contado en TIEMPO y no en vueltas, y eso no
    /// es un capricho.
    ///
    /// Aqui el reloj de `resume_while_interrupted` es EL DE PARED —este test
    /// atraviesa `add_comment` entera, con el agente de verdad y su
    /// `timeout_recv_response` de 50 ms— y no un reloj de mentira como en los
    /// otros dos. Con la cota puesta, el bucle gira hasta que esos 50 ms se
    /// gastan, y MEDIDO en 5 pasadas eso da entre 388.051 y 510.244 vueltas,
    /// segun lo cargada que este la maquina. O sea que CUALQUIER techo de vueltas
    /// aqui elige su desenlace mirando el reloj de pared: por debajo del rango es
    /// un rojo falso, por encima es un numero inventado. Seria justo el test
    /// flaky que este repo ya pago una vez.
    ///
    /// En tiempo no hay ambiguedad: con cota el bucle vuelve en ~50 ms, y sin
    /// ella no vuelve nunca. Un segundo esta 20 veces por encima de lo que tarda
    /// en verde y muy por debajo de lo que tardaria un planton, asi que separa
    /// los dos casos sin tocar ni uno.
    const STORM_TECHO: Duration = Duration::from_secs(1);

    /// Lo que el transporte devuelve al pasarse del techo. No es EINTR a
    /// proposito: es lo que distingue "el bucle no acaba" de "la cota corto".
    const STORM_CEILING_HIT: &str = "techo del test alcanzado: no hay cota";

    impl ureq::unversioned::transport::Transport for AlwaysInterrupted {
        fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
            &mut self.buffers
        }
        fn transmit_output(
            &mut self,
            _amount: usize,
            _timeout: ureq::unversioned::transport::NextTimeout,
        ) -> Result<(), ureq::Error> {
            // La escritura "sale": lo que se mide es la LECTURA de la respuesta,
            // que es por donde entraba el defecto.
            Ok(())
        }
        fn await_input(
            &mut self,
            _timeout: ureq::unversioned::transport::NextTimeout,
        ) -> Result<bool, ureq::Error> {
            if self.started.elapsed() >= STORM_TECHO {
                // El techo del test, no un EINTR: sin cota de produccion el bucle
                // llegaria aqui y el test sale por un ROJO en ~1 s en vez de
                // colgarse sin dar veredicto.
                return Err(ureq::Error::Io(std::io::Error::other(STORM_CEILING_HIT)));
            }
            Err(ureq::Error::Io(std::io::Error::from(
                std::io::ErrorKind::Interrupted,
            )))
        }
        fn is_open(&mut self) -> bool {
            true
        }
        fn is_tls(&self) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct AlwaysInterruptedConnector;

    impl<In: ureq::unversioned::transport::Transport>
        ureq::unversioned::transport::Connector<In> for AlwaysInterruptedConnector
    {
        type Out = Uninterrupted<AlwaysInterrupted>;
        fn connect(
            &self,
            _details: &ureq::unversioned::transport::ConnectionDetails,
            _chained: Option<In>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            // ENVUELTO EN EL `Uninterrupted` DE PRODUCCION: lo que se ejercita es
            // el mismo tipo que monta `agent_with`, no una copia del test.
            Ok(Some(Uninterrupted(AlwaysInterrupted {
                buffers: ureq::unversioned::transport::LazyBuffers::new(1024, 1024),
                started: Instant::now(),
            })))
        }
    }

    #[test]
    fn a_signal_storm_never_tells_the_user_his_card_may_have_moved() {
        // EL CAMINO REAL, MIRANDO EL MENSAJE QUE VE EL USUARIO.
        //
        // Cuando la cota se agotaba propagando el `Interrupted` crudo, por la
        // barra salia palabra por palabra la linea que este modulo documenta
        // como el defecto:
        //
        //   lost contact with .../issue/RM-100/comment while moving RM-100 to
        //   "comment": io: Interrupted system call (os error 4)
        //
        // o sea "tu tarjeta PUEDE haberse movido, ve a mirarlo a mano" cuando el
        // POST no llego a salir. Se comprueba ATRAVESANDO `add_comment` entera
        // —cliente, agente, transporte— y leyendo el `Display` del error, que es
        // el texto exacto que la barra ensena.
        let agent = ureq::Agent::with_parts(
            ureq::Agent::config_builder()
                .timeout_recv_response(Some(Duration::from_millis(50)))
                .timeout_recv_body(Some(Duration::from_millis(50)))
                .http_status_as_error(false)
                .build(),
            AlwaysInterruptedConnector,
            ureq::unversioned::resolver::DefaultResolver::default(),
        );
        let client = JiraClient {
            base: "http://127.0.0.1:1/".into(),
            auth: crate::config::Secret::new("Basic x"),
            agent: agent.clone(),
            poll_agent: agent,
            deadline: None,
        };

        let err = client
            .add_comment("RM-100", "lo que sea")
            .expect_err("con la lectura interrumpida siempre, esto no puede salir bien");
        let shown = err.to_string();

        // EL TECHO, ANTES QUE NADA: si el bucle llego hasta el, es que no hay
        // cota de produccion, y eso se dice CON ESE NOMBRE en vez de dejar que el
        // fallo aparezca disfrazado en la asercion de abajo — o, sin techo, en
        // vez de colgarse sin dar veredicto. Ver `STORM_TECHO`.
        assert!(
            !shown.contains(STORM_CEILING_HIT),
            "la cota EINTR no corto: el bucle giro los {:?} del techo del test",
            STORM_TECHO
        );

        // LO QUE NO PUEDE SALIR: ni la palabra del sintoma ni el numero de errno.
        assert!(
            !shown.contains("Interrupted"),
            "el usuario no puede leer la interrupcion como si fuera el fallo: {}",
            shown
        );
        assert!(
            !shown.contains("os error 4"),
            "ni el errno crudo: {}",
            shown
        );
        // Y LO QUE SI: la palabra del tope, que es lo que de verdad paso.
        assert!(
            shown.contains("timeout"),
            "tiene que decir que se acabo el plazo: {}",
            shown
        );
    }

    #[test]
    fn the_connector_chain_that_ckan_builds_actually_wraps_the_transport() {
        // MATA "quitar el arreglo entero". Los otros tests de la cota ejercitan
        // `resume_while_interrupted` y el `Uninterrupted`, pero ninguno ataba EL
        // CABLE: quitando el `.chain(UninterruptedConnector)` de `connector()`
        // —o sea deshaciendo el arreglo COMPLETO— la suite entera seguia en
        // verde. Un test que ata el tipo no ata el montaje.
        //
        // Aqui se monta la cadena DE PRODUCCION (`connector()`) sobre un
        // transporte que siempre dice que le interrumpieron, y se le pide que
        // conecte: lo que salga tiene que reanudar. Si el `Uninterrupted` no
        // estuviera encadenado, el primer `EINTR` saldria crudo.
        use ureq::unversioned::transport::{Buffers, Connector, Transport};

        let interruptions = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));

        // Un conector que pone DEBAJO de la cadena un transporte que devuelve
        // `EINTR` las dos primeras veces y luego lee bien.
        #[derive(Debug)]
        struct Flaky(std::sync::Arc<std::sync::atomic::AtomicU32>);
        #[derive(Debug)]
        struct FlakyTransport {
            hits: std::sync::Arc<std::sync::atomic::AtomicU32>,
            buffers: ureq::unversioned::transport::LazyBuffers,
            answered: bool,
        }
        impl Transport for FlakyTransport {
            fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
                &mut self.buffers
            }
            fn transmit_output(
                &mut self,
                _a: usize,
                _t: ureq::unversioned::transport::NextTimeout,
            ) -> Result<(), ureq::Error> {
                Ok(())
            }
            fn await_input(
                &mut self,
                _t: ureq::unversioned::transport::NextTimeout,
            ) -> Result<bool, ureq::Error> {
                let n = self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < 2 {
                    return Err(ureq::Error::Io(std::io::Error::from(
                        std::io::ErrorKind::Interrupted,
                    )));
                }
                // Y DESPUES DE LAS DOS INTERRUPCIONES, LA RESPUESTA DE VERDAD.
                // Sin entregar bytes, `ureq` volveria a pedir lectura para
                // siempre y el test se colgaria en vez de medir — que es lo que
                // hizo al escribirlo.
                if self.answered {
                    return Ok(false);
                }
                self.answered = true;
                const ANSWER: &[u8] =
                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
                let buf = self.buffers.input_append_buf();
                buf[..ANSWER.len()].copy_from_slice(ANSWER);
                self.buffers.input_appended(ANSWER.len());
                Ok(true)
            }
            fn is_open(&mut self) -> bool {
                true
            }
            fn is_tls(&self) -> bool {
                false
            }
        }
        impl Connector<()> for Flaky {
            type Out = FlakyTransport;
            fn connect(
                &self,
                _d: &ureq::unversioned::transport::ConnectionDetails,
                _c: Option<()>,
            ) -> Result<Option<Self::Out>, ureq::Error> {
                Ok(Some(FlakyTransport {
                    hits: self.0.clone(),
                    buffers: ureq::unversioned::transport::LazyBuffers::new(1024, 1024),
                    answered: false,
                }))
            }
        }

        // `with_resume`, LA FUNCION DE PRODUCCION: la misma que `agent_with`
        // usa para los dos agentes, montada aqui sobre el transporte de mentira
        // —que es lo que la deja observable sin socket ni tormenta de senales.
        //
        // Que sea `with_resume` y NO un `Uninterrupted` construido aqui es lo
        // que ata EL CABLE: si alguien le quita el `.chain(UninterruptedConnector)`
        // —deshacer el arreglo entero, la mutacion que pasaba las 511 en verde—
        // este test se cae. Con el envoltorio escrito a mano en el test, no.
        let chain = with_resume(Flaky(interruptions.clone()));
        let agent = ureq::Agent::with_parts(
            ureq::Agent::config_builder()
                .timeout_recv_response(Some(Duration::from_secs(3)))
                .http_status_as_error(false)
                .build(),
            chain,
            ureq::unversioned::resolver::DefaultResolver::default(),
        );

        // Sin envolver, este `EINTR` saldria crudo y `call` fallaria con
        // `Interrupted`. Envuelto, se reanuda y el fallo (si lo hay) es otro.
        let out = agent.get("http://127.0.0.1:1/whatever").call();
        let shown = match &out {
            Ok(_) => String::new(),
            Err(e) => e.to_string(),
        };
        assert!(
            !shown.contains("interrupted") && !shown.contains("Interrupted"),
            "la cadena de produccion tiene que reanudar el EINTR, y no lo hizo: {}",
            shown
        );
        // Y la sonda TIENE que haber disparado: sin esto, un transporte que no
        // llegara a leer pasaria el test sin medir nada.
        assert!(
            interruptions.load(std::sync::atomic::Ordering::Relaxed) >= 2,
            "la sonda no llego a interrumpir: no se ha medido nada"
        );
    }
}

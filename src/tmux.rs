//! Todo lo que sabe hablar con tmux.
//!
//! AVISO: la deteccion de estado se apoya en el titulo que Claude Code escribe
//! en el pane. Es formato de presentacion, no una API estable: si cambia en una
//! version futura, todo cae a la columna equivocada. Los patrones estan
//! aislados aqui abajo para que retocarlos sea una linea.

use crate::store::StateDir;
use std::process::Command;

/// Prefijo que Claude Code pone cuando esta idle esperando input.
const IDLE_MARK: char = '\u{2733}'; // ✳

/// Como avisa una sesion de que cerro el modo continuous: creando un fichero.
///
/// Antes esto se hacia fijando el titulo del pane con `printf '\033]2;...\007'`
/// y ckan buscaba el marcador al leer los titulos. NO FUNCIONABA, y el motivo
/// es una carrera imposible de ganar: Claude Code reescribe el titulo del pane
/// en cada frame de su spinner (decimas de segundo), asi que el marcador se
/// borra casi al instante; ckan, que sondea cada ~2s, no llegaba a verlo nunca.
/// Medido: el titulo volvia a su valor normal en menos de un segundo.
///
/// El titulo sirve para ESTADO (working/waiting), que Claude reescribe todo el
/// rato y por eso siempre esta al dia. No sirve para un EVENTO puntual: si
/// nadie mira en ese instante exacto, se pierde para siempre. Un fichero es
/// durable — sigue ahi aunque ckan mire un minuto despues.
///
/// Guardamos un fichero por pane bajo `<state>/ckan/signals/`, con el pane_id
/// saneado como nombre y la palabra `done` o `blocked` dentro.
///
/// El formato es: PRIMERA LINEA el verbo, y el RESTO —si lo hay— el motivo en
/// texto libre. Un fichero con solo el verbo sigue siendo valido, que es lo que
/// escriben las sesiones que ya estaban corriendo cuando esto se amplio.
const SIGNAL_DIR: &str = "signals";

/// Tope del motivo que se acepta del fichero de senal.
///
/// El fichero lo escribe la sesion, o sea que su contenido es tan largo como
/// Claude decida. El motivo acaba en un comentario de Jira y en la barra de
/// estado, y ninguno de los dos sitios gana nada con kilobytes: 2 KB caben de
/// sobra para "necesito la API key de Stripe" y ponen un techo a lo que se
/// manda por la red. El recorte va en frontera de CARACTER, no de byte, para no
/// partir un multibyte y mandar a Jira algo que no es UTF-8 valido.
const MAX_REASON_BYTES: usize = 2 * 1024;

/// Delimitador del heredoc con el que la sesion escribe su senal.
///
/// NO es `EOF`, y el supuesto es fragil justo por eso: un heredoc termina en la
/// linea que sea EXACTAMENTE el delimitador, y `EOF` es precisamente lo que
/// alguien escribe al hablar de ficheros ("I tried to end the file with EOF").
/// Esa linea cerraria el heredoc antes de tiempo y todo lo que el motivo trajera
/// detras se quedaria suelto en la shell COMO COMANDOS. MEDIDO: con `EOF` de
/// delimitador el motivo se corta en esa linea y la siguiente se EJECUTA.
///
/// Con un delimitador que nadie va a teclear por casualidad al explicar que
/// necesita, el texto del motivo no puede cerrar el heredoc. Es mitigacion, no
/// una garantia: lo que la vuelve suficiente es que quien escribe el motivo es
/// la sesion de Claude a la que le hemos dado el comando entero, no un tercero.
const SIGNAL_HEREDOC_TAG: &str = "CKAN_SIGNAL_EOF";

/// Lo que se dice cuando la sesion senalizo un bloqueo sin explicar por que.
///
/// Un motivo vacio no puede quedarse vacio: el comentario de Jira se escribe
/// igual, y una tarjeta que dice "ckan · blocked:" y nada mas no le dice al
/// equipo si la sesion se callo o si el motivo se perdio por el camino.
pub const GENERIC_REASON: &str = "the session signalled it is blocked";

/// Lo que se publica cuando una sesion dice `working` sin decir de que.
///
/// Como `GENERIC_REASON` pero para el tercer estado: la sesion sigue trabajando y
/// no dijo por que tarda, asi que se deja constancia de que sigue viva sin
/// inventarse un motivo.
pub const GENERIC_WORKING: &str = "the session is still working";

/// El hueco que el comando de `blocked` le deja a la sesion para que escriba el
/// motivo.
///
/// Constante y al principio del modulo, no un literal repetido: lo PONE
/// `signal_cmd` y lo tiene que RECONOCER `clean_reason`, y si las dos cadenas se
/// separaran el filtro dejaria de filtrar sin que nada lo dijera. Un test
/// genera el comando de verdad y lo vuelve a parsear para blindar ese enganche.
const REASON_PLACEHOLDER: &str = "<aqui, en una linea, que necesitas de mi>";

/// Lo que una sesion puede senalizar para cerrar el modo continuous.
///
/// `Blocked` lleva el motivo DENTRO y `Done` no, y la asimetria es deliberada:
/// un bloqueo hay que contarlo (acaba en la tarjeta de Jira, donde alguien
/// tiene que leer que hace falta), mientras que un trabajo terminado no necesita
/// explicacion — que termino ya lo dice el verbo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// Termino el trabajo de verdad.
    Done,
    /// No puede seguir sin ti (una credencial, una decision, un comando
    /// interactivo). Sin esta salida, una sesion bloqueada se queda recibiendo
    /// "continua" en bucle sin que nadie pueda avanzar.
    ///
    /// El texto es lo que la sesion escribio tras el verbo, ya recortado y sin
    /// espacios de sobra. Vacio si no escribio nada: quien lo publique decide
    /// con que texto generico rellenarlo (ver `GENERIC_REASON`).
    Blocked { reason: String },
    /// Sigue trabajando SOLA, sin necesitar nada de ti: espera un proceso, una
    /// carga, un build. Es el TERCER estado que faltaba —ni terminada ni
    /// bloqueada— y sin el, una sesion que solo espera tiempo de maquina tenia
    /// que mentir con `blocked` (falso: no te necesita) o `done` (falso: no ha
    /// terminado). MEDIDO: una sesion lo articulo sola al no caber en ninguno.
    ///
    /// No apaga el continuous ni mueve la tarjeta de In Progress: la sesion sigue
    /// viva y trabajando. Lo unico que hace es CALLAR el aviso del minuto —ckan ya
    /// sabe por que espera— y dejar constancia del progreso.
    ///
    /// El texto es la frase de que espera, mismo tratamiento que el de `Blocked`.
    Working { note: String },
}

/// Directorio donde las sesiones dejan sus senales. Cuelga del MISMO
/// `StateDir` que el board y las asignaciones: antes cada uno derivaba la ruta
/// del entorno por su cuenta, y ahora se recibe ya resuelta (ver `StateDir`).
pub fn signal_dir(state: &StateDir) -> std::path::PathBuf {
    state.file(SIGNAL_DIR)
}

/// Nombre de fichero para un pane. El id de tmux (`%17`) lleva un `%` que no
/// queremos en una ruta, asi que nos quedamos con lo alfanumerico.
fn signal_name(pane_id: &str) -> String {
    pane_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// Ruta del fichero de senal de un pane.
pub fn signal_path(state: &StateDir, pane_id: &str) -> std::path::PathBuf {
    signal_dir(state).join(signal_name(pane_id))
}

/// Crea el directorio de senales si no esta.
///
/// Lo crea CKAN y no la sesion cuando el mensaje que se le manda le pide
/// ESCRIBIR UN FICHERO en vez de ejecutar un comando: `signal_cmd` lleva su
/// `mkdir -p` dentro porque es una linea de shell, pero pedirle a la sesion que
/// escriba con su propia herramienta de ficheros —que es lo que el usuario pidio
/// literalmente, *"documenta el input que esperas en el fichero ..."*— deja el
/// directorio sin nadie que lo cree. Y un fichero que no se puede escribir es una
/// instruccion que no se puede cumplir: la sesion se quedaria parada igual y sin
/// dejar rastro, que es el defecto entero.
///
/// Un fallo al crearlo no se propaga: quien lo llama esta a punto de mandar un
/// aviso, y no mandarlo por no poder crear un directorio seria cambiar un
/// problema por otro. Si el directorio no aparece, `read_signal` simplemente no
/// leera nada y todo queda como antes de este aviso.
pub fn ensure_signal_dir(state: &StateDir) {
    let _ = std::fs::create_dir_all(signal_dir(state));
}

/// Lee la senal que haya dejado un pane, si la hay.
///
/// El verbo es la PRIMERA LINEA y el motivo es todo lo que venga detras. Se
/// parte por la primera linea y no se mira el fichero entero como antes
/// (`raw.trim()` contra `"done"`/`"blocked"`) porque ahora puede traer texto
/// detras; un fichero con SOLO el verbo se sigue leyendo igual, que es lo que
/// escriben las sesiones a las que ya se les dijo el comando viejo.
pub fn read_signal(state: &StateDir, pane_id: &str) -> Option<Signal> {
    let raw = std::fs::read_to_string(signal_path(state, pane_id)).ok()?;
    parse_signal(&raw)
}

/// La parte de `read_signal` que no toca el disco: recibe el contenido y decide.
///
/// Va aparte para poder EJERCITARLA con cada forma que puede traer el fichero
/// (solo el verbo, verbo y motivo, un motivo enorme, basura) sin escribir en el
/// directorio de senales del usuario.
fn parse_signal(raw: &str) -> Option<Signal> {
    let mut parts = raw.splitn(2, '\n');
    // El verbo se compara SIN mayusculas, igual que ya se comparaba sin espacios
    // de sobra. Lo escribe una sesion de Claude en lenguaje natural y `Blocked`
    // con mayuscula es una forma tan probable como la otra; con la comparacion
    // exacta esa senal se ignoraba entera, o sea que el modo seguia encendido y
    // la sesion seguia recibiendo nudges — el fallo original que esta feature
    // existe para eliminar. El `trim` ya estaba y esto no: era una
    // inconsistencia, no una decision.
    let verb = parts.next().unwrap_or("").trim().to_lowercase();
    let rest = parts.next().unwrap_or("");
    match verb.as_str() {
        "done" => Some(Signal::Done),
        "blocked" => Some(Signal::Blocked {
            reason: clean_reason(rest),
        }),
        // El tercer verbo, y su texto se limpia igual que el del bloqueo: es una
        // frase para una persona que acaba en la barra y en Jira.
        "working" => Some(Signal::Working {
            note: clean_reason(rest),
        }),
        // Contenido que no reconocemos: lo ignoramos en vez de adivinar. Mejor
        // seguir dando nudges que apagar el modo por un fichero corrupto.
        _ => None,
    }
}

/// Deja el motivo en una sola linea, recortado al tope y sin espacios de sobra.
///
/// Las lineas se pegan con un espacio en vez de conservarse: el destino es un
/// comentario de Jira y la barra de estado, y en la barra un salto de linea no
/// se ve — lo que hay detras del salto simplemente no existiria para el usuario.
///
/// El recorte es en frontera de CARACTER aunque el tope sea en bytes, mismo
/// criterio que `jira::flatten_adf`: cortar a medias un acento o un ideograma
/// daria una cadena que no es UTF-8 valido.
///
/// La linea que sigue siendo el HUECO SIN RELLENAR se descarta. El comando se lo
/// damos hecho a la sesion, asi que ejecutarlo sin editar la linea de en medio
/// es el fallo de copiar y pegar mas natural que hay, y publicarla dejaria en
/// Jira un comentario firmado por ckan que no dice nada. Descartada aqui, el
/// motivo queda vacio y `app.rs` lo rellena con `GENERIC_REASON`, que al menos
/// dice algo cierto: que la sesion senalizo un bloqueo sin explicarlo.
fn clean_reason(raw: &str) -> String {
    let joined = raw
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && *l != REASON_PLACEHOLDER)
        .collect::<Vec<_>>()
        .join(" ");
    if joined.len() <= MAX_REASON_BYTES {
        return joined;
    }
    let end = joined
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|i| *i <= MAX_REASON_BYTES)
        .last()
        .unwrap_or(0);
    joined[..end].trim_end().to_string()
}

/// El comando que le pedimos a la sesion que ejecute para senalizar. Va dentro
/// del mensaje de "continua", asi que tiene que ser una linea que funcione tal
/// cual en cualquier shell.
///
/// Para `blocked` el comando lleva un hueco donde la sesion escribe el motivo, y
/// se lo damos con un heredoc y no con `echo "..."`: el motivo lo redacta
/// Claude en lenguaje natural, asi que llevara comillas, acentos y muy
/// probablemente rutas o comandos entre backticks. Dentro de unas comillas
/// dobles el shell expandiria `$(...)` y `` ` ` `` de ese texto ANTES de
/// escribirlo, ejecutando lo que la sesion solo queria citar. El heredoc con el
/// delimitador entrecomillado no expande nada.
///
/// El delimitador del heredoc es `SIGNAL_HEREDOC_TAG` y NO `EOF`; ver alli.
pub fn signal_cmd(state: &StateDir, pane_id: &str, sig: &Signal) -> String {
    match sig {
        Signal::Done => format!(
            "mkdir -p {dir} && echo done > {path}",
            dir = signal_dir(state).display(),
            path = signal_path(state, pane_id).display(),
        ),
        Signal::Blocked { .. } => format!(
            "mkdir -p {dir} && cat > {path} <<'{tag}'\nblocked\n{hole}\n{tag}",
            dir = signal_dir(state).display(),
            path = signal_path(state, pane_id).display(),
            tag = SIGNAL_HEREDOC_TAG,
            hole = REASON_PLACEHOLDER,
        ),
        Signal::Working { .. } => format!(
            "mkdir -p {dir} && cat > {path} <<'{tag}'\nworking\n{hole}\n{tag}",
            dir = signal_dir(state).display(),
            path = signal_path(state, pane_id).display(),
            tag = SIGNAL_HEREDOC_TAG,
            hole = REASON_PLACEHOLDER,
        ),
    }
}

/// Borra la senal de un pane. La consumimos al actuar sobre ella para que una
/// senal vieja no vuelva a cerrar el modo la proxima vez que lo actives.
pub fn clear_signal(state: &StateDir, pane_id: &str) {
    let _ = std::fs::remove_file(signal_path(state, pane_id));
}

/// Caracteres de spinner braille que usa mientras trabaja. Todos caen en el
/// bloque Braille Patterns (U+2800..=U+28FF); ver `is_busy_mark`. Se conserva
/// como registro de los frames vistos en la practica, aunque la deteccion use
/// el rango completo.
#[allow(dead_code)]
const BUSY_MARKS: &[char] = &[
    '\u{2801}', '\u{2802}', '\u{2804}', '\u{2808}', '\u{2810}', '\u{2820}', '\u{2840}', '\u{2880}',
    '\u{2807}', '\u{280b}', '\u{280d}', '\u{2819}', '\u{2839}', '\u{2838}', '\u{283c}', '\u{2834}',
    '\u{2826}', '\u{2827}', '\u{2807}', '\u{280f}', '\u{2810}',
];

/// Un caracter de spinner de trabajo. Aceptamos todo el bloque Braille
/// (U+2800..=U+28FF), no solo la lista fija: Claude rota entre muchos frames y
/// una version futura podria anadir mas. La lista de arriba se conserva por
/// claridad de que frames hemos visto en la practica.
fn is_busy_mark(c: char) -> bool {
    ('\u{2800}'..='\u{28FF}').contains(&c)
}

/// Reconoce un pane de Claude Code por la marca que escribe al principio de su
/// titulo: spinner braille mientras trabaja, o ✳ cuando te espera. Nos apoyamos
/// en el TITULO y no en el nombre del comando (`pane_current_command`) porque
/// ese depende de como se lance Claude: directo da "claude", pero un wrapper
/// (p. ej. claude-guard.sh) deja "bash" y no lo detectariamos. La marca del
/// titulo la escribe Claude, asi que sobrevive a cualquier lanzador.
fn looks_like_claude(title: &str) -> bool {
    match title.chars().next() {
        Some(c) => c == IDLE_MARK || is_busy_mark(c),
        None => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Working,
    Waiting,
}

#[derive(Debug, Clone)]
pub struct Pane {
    /// Identificador estable de tmux (%17). Sobrevive a renumeraciones.
    pub id: String,
    /// Posicion legible (0:2.1). Cambia si reordenas la ventana.
    pub loc: String,
    pub window: String,
    pub title: String,
    pub state: State,
    /// Timestamp de la ULTIMA SALIDA del pane, tal cual lo da tmux
    /// (`window_activity`, segundos epoch). Es la senal con la que `apply_refresh`
    /// decide el estado: una sesion que trabaja imprime y este numero avanza; una
    /// parada esperandote lo deja quieto.
    ///
    /// El estado NO se decide aqui —`list_claude_panes` no tiene memoria entre
    /// refrescos— sino en `apply_refresh`, que compara este valor con el de la
    /// vuelta anterior. Ver alli. El campo `state` de arriba nace como
    /// `Working` provisional y se recalcula.
    pub activity: u64,
}

fn tmux(args: &[&str]) -> Option<String> {
    let out = Command::new("tmux").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Lee todos los panes que estan corriendo Claude y los clasifica.
///
/// Aqui SI colapsamos el fallo del comando en una lista vacia, al reves que
/// `list_pane_ids`, y la diferencia es deliberada: esta lista solo decide QUE SE
/// PINTA — las marcas de estado y los contadores de tiempo del tablero. Un tmux
/// que no responde deja el tablero sin sesiones durante un refresco y el
/// siguiente lo repuebla; no borra nada de disco. La otra lista decide PODAR el
/// registro, que es permanente, y por eso tiene que distinguir "no hay" de "no
/// lo se".
pub fn list_claude_panes() -> Vec<Pane> {
    // Se pide TAMBIEN `window_activity`: el timestamp de la ultima salida, que es
    // la senal con la que `apply_refresh` decide el estado. Ver el campo `activity`
    // de `Pane` y `state` de este mismo fichero.
    let fmt = "#{pane_id}\t#{session_name}:#{window_index}.#{pane_index}\t#{window_name}\t#{pane_current_command}\t#{window_activity}\t#{pane_title}";
    let raw = match tmux(&["list-panes", "-a", "-F", fmt]) {
        Some(r) => r,
        None => return Vec::new(),
    };

    let mut panes = Vec::new();
    for line in raw.lines() {
        // `splitn(6)` y no `split`: el TITULO es el ultimo campo y puede llevar
        // tabuladores dentro. Partir sin limite trocearia un titulo con un `\t`
        // y descuadraria todo lo demas.
        let f: Vec<&str> = line.splitn(6, '\t').collect();
        if f.len() < 6 {
            continue;
        }
        let (id, loc, window, _cmd, activity, title) = (f[0], f[1], f[2], f[3], f[4], f[5]);
        // Detectamos por la marca del titulo, no por el comando: asi funciona
        // tanto con `claude` directo como bajo un wrapper (claude-guard.sh, cg).
        if !looks_like_claude(title) {
            continue;
        }

        // EL ESTADO NO SALE DEL TITULO. Claude Code paso a usar `✳` SIEMPRE —tanto
        // trabajando como esperando— con una frase detras que no distingue el
        // estado (MEDIDO: `✳ Claude Code` aparece mientras la sesion trabaja). La
        // marca solo sirve ya para RECONOCER que es Claude (`looks_like_claude`),
        // no para saber que hace. Nace `Working` y lo recalcula `apply_refresh`
        // con `activity`; ver alli.
        let state = State::Working;
        let activity: u64 = activity.trim().parse().unwrap_or(0);

        // Quitamos la marca y el espacio para quedarnos con el nombre limpio.
        let clean = title
            .chars()
            .skip(1)
            .collect::<String>()
            .trim()
            .to_string();

        panes.push(Pane {
            id: id.to_string(),
            loc: loc.to_string(),
            window: window.to_string(),
            title: if clean.is_empty() {
                title.to_string()
            } else {
                clean
            },
            state,
            activity,
        });
    }
    panes
}

/// Lee las ultimas lineas visibles de un pane, para DESEMPATAR el estado cuando
/// la actividad no basta.
///
/// La actividad decide el caso normal —si el pane imprime, trabaja—; el dudoso es
/// una sesion que lleva un rato callada: puede estar PENSANDO (sigue trabajando,
/// no imprime) o ESPERANDOTE. Ahi se mira la pantalla: la caja de entrada de
/// Claude Code, cuando espera, dibuja su prompt. Es un desempate de mejor
/// esfuerzo —si Claude Code cambia ese dibujo, se degrada a "trabajando", que es
/// el lado seguro (no esconde trabajo)— y por eso NO es la senal principal.
pub fn pane_tail(pane_id: &str) -> Option<String> {
    // `-p` a stdout, `-t` el pane. Sin `-e` para no traer secuencias de color que
    // ensuciarian la busqueda.
    tmux(&["capture-pane", "-p", "-t", pane_id])
}

/// Salta el foco de tmux al pane indicado.
pub fn focus_pane(pane_id: &str) {
    let _ = tmux(&["switch-client", "-t", pane_id]);
    let _ = tmux(&["select-pane", "-t", pane_id]);
}

/// Escribe texto en un pane SIN mandar Enter. El usuario revisa y lanza.
/// Usamos `-l` (literal) para que el texto no se interprete como nombres de tecla.
pub fn send_text(pane_id: &str, text: &str) {
    let _ = tmux(&["send-keys", "-t", pane_id, "-l", text]);
}

/// Escribe texto en un pane Y manda Enter, EN EL SERVIDOR que se le diga.
/// Mandamos el texto literal (`-l`) y el Enter como pulsacion aparte para que no
/// se interprete el propio texto.
///
/// Sirve para hablar con una sesion YA VIVA, que es donde funciona: hay prompt
/// esperando y nadie compite por las pulsaciones. NO sirve para darle el
/// contexto inicial a una sesion recien creada — ahi Claude puede estar en el
/// dialogo de confianza, que se traga el texto y contesta al Enter; eso va en el
/// `argv` (ver `new_window_on`).
///
/// # `server`: PRODUCCION PASA `None` Y NO CAMBIA NADA
///
/// `None` es el servidor por defecto, exactamente como antes. El parametro existe
/// por el MISMO motivo MEDIDO que en `new_window_on` y `pane_exists_on`: los ids
/// de tmux (`%0`, `%1`) existen en TODOS los servidores, asi que un `-t %0` sin
/// socket resuelve en el servidor POR DEFECTO. Aqui eso no seria un fallo visible
/// sino TEXTO TECLEADO EN UN PANE DE LA SESION DEL USUARIO, que es el peor efecto
/// posible de un test.
///
/// NO HAY VERSION SIN EL PARAMETRO, y eso es deliberado: un `send_line(pane, txt)`
/// de comodidad es exactamente la llamada que el siguiente escribe sin pensar, y
/// el dano no se ve en la suite —sale verde— sino en la ventana del usuario.
/// *Cerrar la raiz es mejor que documentar la trampa.*
///
/// La alternativa —fijar `$TMUX` o `TMUX_TMPDIR` desde el test— es una variable
/// DEL PROCESO: cambiarla condiciona a los tests que corren en paralelo.
pub fn send_line_on(server: Option<&str>, pane_id: &str, text: &str) {
    let mut argv = Vec::new();
    if let Some(sock) = server {
        argv.extend_from_slice(&["-L", sock]);
    }
    let base = argv.len();
    argv.extend_from_slice(&["send-keys", "-t", pane_id, "-l", text]);
    let _ = tmux(&argv);
    argv.truncate(base);
    argv.extend_from_slice(&["send-keys", "-t", pane_id, "Enter"]);
    let _ = tmux(&argv);
}

/// Abre una VENTANA NUEVA titulada `title`, con `cwd` como directorio de
/// trabajo, y devuelve el `pane_id` de su unico pane.
///
/// # POR QUE VENTANA NUEVA Y NO UN SPLIT DE LA ACTUAL
///
/// Porque el valor del tablero de Jira es poder ver EN UNA VENTANA que esta
/// haciendo cada tarea, y `split-window` parte justamente esa. Con el tope de 3
/// tareas por proyecto y 4 proyectos configurados, el tablero podia acabar
/// compartiendo su ventana con hasta 12 panes: la TUI se queda sin sitio y deja
/// de cumplir su premisa. La sesion de trabajo se mira ENTERA, en su ventana; el
/// tablero se mira ENTERO, en la suya.
///
/// # `-d`: EL FOCO NO SALTA
///
/// La regla de la casa es que si una accion mueve algo el foco la sigue, y aqui
/// es AL REVES a proposito: lo que se mueve es una ventana nueva, y el usuario se
/// queda mirando el tablero. Arrancar tres stories seguidas con salto de foco
/// haria perder el tablero tres veces. Para ir a la sesion ya esta la tecla de
/// siempre.
///
/// # `-n <title>`: EL TITULO ES LA CLAVE, NO EL SUMMARY
///
/// El nombre de ventana se recorta a pocas columnas en la barra de estado de
/// tmux, y los summaries reales del usuario pasan de 100 caracteres, asi que un
/// nombre hecho con el summary NO SE RENDERIZA: *un texto que no se renderiza no
/// existe*. La clave (`IK-4`) identifica de un vistazo y cabe siempre. Quien
/// compone el titulo es quien sabe para que es la ventana — el arranque, el
/// despliegue y la comprobacion de produccion abren TRES ventanas sobre la MISMA
/// story, y sin sufijo se llamarian igual.
///
/// `-P -F '#{pane_id}'` no es un adorno: sin pedirle a tmux que imprima el id del
/// pane que acaba de crear habria que adivinar cual es de la lista, y eso es una
/// carrera — otro pane creado en el mismo instante (o el propio Claude aun sin
/// escribir su titulo) daria el id equivocado, y el registro story<->pane
/// apuntaria a la sesion de otro.
///
/// LO QUE SE DEVUELVE SIGUE SIENDO UN `pane_id`, y eso es deliberado: `Assignments`
/// y `PaneRegistry` indexan por pane, y `pane_exists_on` pregunta por pane. Con
/// `#{pane_id}` la ventana nueva se registra EXACTAMENTE con la misma forma que el
/// split de antes, asi que reutilizar, podar y las marcas de disco siguen igual.
///
/// `args` son los argumentos del propio `cmd`, y viajan en su `argv`. Que sean
/// una lista y no un string pegado es lo que hace segura la llamada: tmux
/// documenta que el comando en VARIOS argumentos se ejecuta DIRECTAMENTE, sin
/// `sh -c`, y esta MEDIDO — un argumento con `$(id)`, backticks, comillas,
/// acentos y emoji llega al proceso byte a byte, sin que el shell lo toque. Con
/// el comando en un solo argumento tmux si mete `sh -c` por medio y ese mismo
/// texto se ejecutaria.
///
/// Por aqui va el contexto inicial de la sesion, y no por `send_line`: al
/// arrancar, Claude puede estar en su dialogo de confianza ("Is this a project
/// you trust?"), que se come el texto entero y responde al Enter. En el `argv`
/// no hay carrera que ganar — el proceso nace con el mensaje puesto.
/// # `server`: POR QUE EXISTE EL PARAMETRO, Y POR QUE PRODUCCION PASA `None`
///
/// Produccion pasa `None`: servidor por defecto y sesion actual, que `$TMUX`
/// resuelve sin ambiguedad — la ventana nueva sale en la sesion donde corre el
/// tablero, que es donde el usuario la va a buscar.
///
/// Lo que el parametro compra es poder MEDIR la ventana DE VERDAD sin tocar las
/// sesiones del usuario, y hace falta LA PAREJA ENTERA —socket y destino— porque
/// el socket es lo unico que elige SERVIDOR. MEDIDO con el split que habia antes:
/// el `-t %0` de un servidor desechable resolvia en el servidor POR DEFECTO,
/// donde ese id tambien existe, y el pane acabo en la sesion del usuario. Un test
/// que corre fuera de tmux tampoco tiene `$TMUX`, asi que sin `-t` la sesion
/// elegida es la ultima activa del servidor por defecto — otra vez la del
/// usuario.
///
/// La alternativa era fijar `$TMUX` o `TMUX_TMPDIR` desde el test, y las dos son
/// variables DEL PROCESO: cambiarlas condiciona a los demas tests, que corren en
/// paralelo, que es como se fabrica un test flaky.
///
/// EL DESTINO TIENE QUE SER UNA SESION, Y EN SU FORMA INEQUIVOCA (`w:`, con los
/// dos puntos). MEDIDO, y las tres formas fallan distinto:
///
/// - `-t %0` (un PANE, que es lo que valia para `split-window`) -> `can't specify
///   pane here`;
/// - `-t w:0` o `-t @0` (una VENTANA) -> `create window failed: index 0 in use`,
///   porque para `new-window` un destino con indice significa "crea la ventana EN
///   ESE INDICE";
/// - `-t w` a secas -> AMBIGUO: tmux lo resuelve primero como ventana llamada
///   `w`, asi que en cuanto una ventana se llama como su sesion vuelve a salir
///   `index 0 in use`.
///
/// Quien compone ese destino es `testtmp::DisposableServer`, que ya lo guarda con
/// los dos puntos. Produccion no pasa por aqui: con `None` no hay `-t` que
/// resolver y la ventana sale en la sesion que dice `$TMUX`.
pub fn new_window_on(
    server: Option<(&str, &str)>,
    title: &str,
    cwd: &str,
    cmd: &str,
    args: &[&str],
) -> Option<String> {
    let mut argv = Vec::new();
    if let Some((sock, target)) = server {
        argv.extend_from_slice(&["-L", sock]);
        argv.extend_from_slice(&["new-window", "-d", "-t", target]);
    } else {
        argv.extend_from_slice(&["new-window", "-d"]);
    }
    argv.extend_from_slice(&["-n", title]);
    argv.extend_from_slice(&["-c", cwd, "-P", "-F", "#{pane_id}", cmd]);
    argv.extend_from_slice(args);
    let out = tmux(&argv)?;
    let id = out.trim();
    // tmux puede salir con exito y no imprimir nada si el formato no resuelve.
    // Un id vacio es peor que un fallo: se registraria como pane bueno y
    // cualquier `send-keys` posterior iria al pane activo, que es otro.
    if id.is_empty() {
        return None;
    }
    Some(id.to_string())
}

/// Los ids de TODOS los panes vivos, sean de Claude o no.
///
/// Esta es la lista buena para decidir si una asignacion del registro sigue
/// viva, y `list_claude_panes` NO lo es: esa filtra por la marca del titulo, que
/// un pane puede no tener todavia (o nunca). MEDIDO: un pane con `claude` real
/// dentro, parado en el prompt de confianza del proyecto, mantuvo el titulo
/// heredado del shell durante mas de 20 segundos sin pintar marca. Podar contra
/// la lista filtrada daba ese pane por muerto y borraba su asignacion, con lo
/// que la story perdia su pane y arrancarla de nuevo abria un segundo pane sobre
/// el mismo worktree.
///
/// Dicho de otro modo: la marca del titulo responde a "que esta haciendo", no a
/// "existe". Para lo segundo se pregunta por existencia.
///
/// EL RETORNO ES `Option` A PROPOSITO, y no es cosmetico. Antes devolvia
/// `Vec::new()` cuando el comando fallaba, indistinguible de "no hay ni un pane
/// vivo". Quien recibe esa lista PODA el registro de asignaciones, asi que un
/// tmux que no responde borraba del disco todas las asignaciones de golpe, sin
/// avisar y sin vuelta atras: se perdia el vinculo story<->pane<->worktree, la
/// story aparecia huerfana y pulsar `s` abria un segundo pane sobre el mismo
/// worktree. MEDIDO con un `tmux` de mentira que sale con 1: el registro pasaba
/// de una asignacion a cero.
///
/// Un fallo del comando NO es un valor de negocio. `None` es "no lo se" y
/// `Some(vec![])` es "no hay ninguno"; quien decida destruir algo tiene que
/// tratarlos distinto. NO conviertas el `None` en un vector vacio en el punto de
/// uso: eso reintroduce exactamente este fallo.
pub fn list_pane_ids() -> Option<Vec<String>> {
    let out = tmux(&["list-panes", "-a", "-F", "#{pane_id}"])?;
    Some(
        out.lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

/// Si un pane existe ahora mismo, o `None` si no se pudo preguntar.
///
/// Se pregunta por su id, no por la lista de panes de Claude: un pane recien
/// abierto puede no tener aun el titulo por el que `list_claude_panes` lo
/// reconoceria.
///
/// Devuelve `Option` por el mismo motivo que `list_pane_ids`: colapsar un fallo
/// del comando en `false` es afirmar que el pane murio. Su consumidor decide con
/// eso si REUTILIZA la sesion de una story o abre otra, y un `false` inventado
/// pone dos sesiones de Claude sobre el mismo worktree pisandose los ficheros.
/// `server` dice EN QUE SERVIDOR se pregunta.
///
/// Produccion pasa `None` —servidor por defecto, exactamente como antes— y existe
/// por lo mismo que `new_window_on`: preguntar por un pane del servidor desechable
/// al servidor POR DEFECTO da la respuesta de otro sitio, y con los ids de tmux
/// (`%0`, `%1`) eso no es un fallo evidente sino un `true` equivocado.
pub fn pane_exists_on(server: Option<&str>, pane_id: &str) -> Option<bool> {
    let mut argv = Vec::new();
    if let Some(sock) = server {
        argv.extend_from_slice(&["-L", sock]);
    }
    argv.extend_from_slice(&["list-panes", "-a", "-F", "#{pane_id}"]);
    let out = tmux(&argv)?;
    Some(out.lines().any(|l| l.trim() == pane_id))
}

/// Copia al portapapeles. En esta VM no hay X11, asi que la via real es OSC52
/// (set-clipboard external + allow-passthrough on, ya verificados).
/// El buffer de tmux queda siempre como red de seguridad: prefix+] pega.
pub fn copy(text: &str) {
    use std::io::Write;
    use std::process::Stdio;

    if let Ok(mut ch) = Command::new("tmux")
        .args(["load-buffer", "-w", "-"])
        .stdin(Stdio::piped())
        .spawn()
    {
        if let Some(mut si) = ch.stdin.take() {
            let _ = si.write_all(text.as_bytes());
        }
        let _ = ch.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un `StateDir` de mentira para los tests que solo COMPONEN rutas o
    /// comandos. Ninguno de ellos escribe: lo que miden es la forma de la ruta,
    /// asi que basta con una raiz fija y no hace falta crear nada en disco.
    ///
    /// Y ahora es cierto de verdad: `StateDir::file()` compone sin tocar el
    /// disco, y quien crea la carpeta son los dos caminos de escritura (ver
    /// `StateDir::ensure_dir`). Mientras esto valia solo como intencion, esta
    /// raiz se creaba sola en el temporal en cada `cargo test`.
    fn a_state() -> StateDir {
        // Bajo la raiz del proceso como todo lo demas, aunque aqui no se escriba:
        // un `/tmp` a pelo escrito a mano es como empezaron las 16 familias que
        // esta ronda recoge, y dejar el patron a la vista invita a repetirlo.
        StateDir::at(crate::testtmp::root().join("tmux-tests"))
    }

    #[test]
    fn a_file_with_only_the_verb_still_works() {
        // COMPATIBILIDAD HACIA ATRAS, y no es teorica: es lo que escriben las
        // sesiones a las que ya se les dio el comando viejo (`echo blocked >
        // ...`), que siguen vivas cuando ckan se actualiza. Si esto dejara de
        // leerse, esas sesiones se quedarian recibiendo nudges para siempre.
        assert_eq!(parse_signal("done\n"), Some(Signal::Done));
        assert_eq!(
            parse_signal("blocked\n"),
            Some(Signal::Blocked {
                reason: String::new()
            })
        );
        // Y sin salto de linea final, que es como lo deja un `printf`.
        assert_eq!(parse_signal("blocked"), Some(Signal::Blocked { reason: String::new() }));
    }

    #[test]
    fn working_is_the_third_signal_with_its_note() {
        // EL TERCER ESTADO: la sesion sigue trabajando sola y dice de que. Antes
        // solo cabian `blocked`/`done`, y una sesion que solo esperaba tiempo de
        // maquina tenia que mentir con uno de los dos. MEDIDO: una sesion lo
        // articulo sola al no caber en ninguno.
        assert_eq!(
            parse_signal("working\nesperando a que cargue el modelo\n"),
            Some(Signal::Working {
                note: "esperando a que cargue el modelo".into()
            })
        );
        // Solo el verbo, como los otros dos: nota vacia, que el llamante rellena.
        assert_eq!(
            parse_signal("working"),
            Some(Signal::Working { note: String::new() })
        );
        // Sin mayusculas, igual que done/blocked.
        assert_eq!(
            parse_signal("Working\nsigo\n"),
            Some(Signal::Working { note: "sigo".into() })
        );
    }

    #[test]
    fn a_preview_line_under_done_does_not_break_the_reader() {
        // PREVIEW-01: a story session that publishes a preview writes the URL as a
        // SECOND line `preview: <url>` under the first line `done`. `parse_signal`
        // takes the first line as the verb and, for `done`, ignores the rest, so
        // the extra line rides the existing signal without a new IPC and without
        // changing this reader. If this ever regressed, the coordinator would stop
        // seeing sessions as finished.
        assert_eq!(
            parse_signal("done\npreview: https://tunnel1.javi.one\n"),
            Some(Signal::Done)
        );
        // And with no trailing newline, the shape a `printf` leaves.
        assert_eq!(
            parse_signal("done\npreview: https://dev1.revolucionmusic.com"),
            Some(Signal::Done)
        );
    }

    #[test]
    fn the_reason_is_everything_after_the_first_line() {
        assert_eq!(
            parse_signal("blocked\nNecesito la API key de Stripe.\n"),
            Some(Signal::Blocked {
                reason: "Necesito la API key de Stripe.".into()
            })
        );
    }

    #[test]
    fn a_multi_line_reason_becomes_one_line() {
        // El motivo acaba en la barra de estado, donde un salto de linea no se
        // ve: lo que fuera detras del salto no existiria para el usuario.
        assert_eq!(
            parse_signal("blocked\nprimera\n\nsegunda\n"),
            Some(Signal::Blocked {
                reason: "primera segunda".into()
            })
        );
    }

    #[test]
    fn the_verb_is_read_whatever_case_the_session_wrote_it_in() {
        // El verbo lo escribe una sesion de Claude, que redacta en lenguaje
        // natural: `Blocked` con mayuscula es tan probable como `blocked`. Con
        // la comparacion exacta esa senal se ignoraba entera, el modo seguia
        // encendido y la sesion seguia recibiendo nudges — el fallo original que
        // esta feature existe para eliminar. El `trim` ya estaba, asi que
        // `"  blocked  "` si funcionaba: era una inconsistencia, no una
        // decision.
        assert_eq!(
            parse_signal("Blocked\nfalta la API key\n"),
            Some(Signal::Blocked {
                reason: "falta la API key".into()
            })
        );
        assert_eq!(parse_signal("DONE\n"), Some(Signal::Done));
        assert_eq!(parse_signal("Done"), Some(Signal::Done));
        assert_eq!(
            parse_signal("  BLOCKED  \nfalta algo"),
            Some(Signal::Blocked {
                reason: "falta algo".into()
            })
        );
    }

    #[test]
    fn the_placeholder_nobody_replaced_never_reaches_jira() {
        // El comando se lo damos hecho a la sesion, asi que ejecutarlo SIN
        // editar la linea de en medio es el fallo de copiar y pegar mas natural
        // que hay. Publicarlo dejaria en la tarjeta un comentario firmado por
        // ckan que no dice nada. Cae a motivo vacio, y `app.rs` lo rellena con
        // el texto generico, que al menos es cierto.
        assert_eq!(
            parse_signal(&format!("blocked\n{}\n", REASON_PLACEHOLDER)),
            Some(Signal::Blocked {
                reason: String::new()
            })
        );
        // Y si la sesion escribio el motivo DEBAJO sin borrar el hueco, lo que
        // se publica es el motivo: descartar la linea buena por culpa de la
        // otra seria perder informacion del usuario en silencio.
        assert_eq!(
            parse_signal(&format!(
                "blocked\n{}\nnecesito la API key de Stripe\n",
                REASON_PLACEHOLDER
            )),
            Some(Signal::Blocked {
                reason: "necesito la API key de Stripe".into()
            })
        );
    }

    #[test]
    fn the_command_we_hand_out_is_the_one_the_filter_recognises() {
        // El enganche entre las dos mitades. Si el texto del hueco cambiara en
        // `signal_cmd` y no en el filtro, este dejaria de filtrar sin que nada
        // lo dijera y el comentario vacio volveria. El comando REAL se genera
        // aqui en vez de escribirse a mano, que es lo que hace que la prueba
        // mida el enganche y no una copia.
        let cmd = signal_cmd(&a_state(), "%17", &Signal::Blocked { reason: String::new() });
        assert!(cmd.contains(REASON_PLACEHOLDER), "{}", cmd);
        // Y el fichero que ese comando escribe, leido tal cual, no publica nada.
        let written = cmd
            .split_once(&format!("<<'{}'\n", SIGNAL_HEREDOC_TAG))
            .map(|(_, rest)| rest)
            .and_then(|rest| rest.split_once(&format!("\n{}", SIGNAL_HEREDOC_TAG)))
            .map(|(body, _)| body.to_string())
            .expect("el comando lleva un heredoc");
        assert_eq!(
            parse_signal(&written),
            Some(Signal::Blocked {
                reason: String::new()
            }),
            "el comando sin editar no puede producir un motivo: {}",
            written
        );
    }

    #[test]
    fn a_verb_that_is_not_recognised_is_ignored() {
        // Un fichero corrupto no puede apagar el modo: mejor seguir dando
        // nudges que dar por terminada una sesion que no lo dijo.
        assert_eq!(parse_signal("finished\nlo que sea"), None);
        assert_eq!(parse_signal(""), None);
        // Y el verbo tiene que ser la PRIMERA linea: un fichero que solo
        // menciona la palabra mas abajo no es una senal.
        assert_eq!(parse_signal("algo\nblocked"), None);
    }

    #[test]
    fn a_reason_with_shell_syntax_is_kept_as_text() {
        // Nada de esto se ejecuta ni se reinterpreta aqui: es texto y se queda
        // como texto. Quien lo escriba en Jira lo mandara como valor JSON.
        let raw = "blocked\nfalta $(id) y `whoami`, con \"comillas\" y 'apostrofes'";
        let Some(Signal::Blocked { reason }) = parse_signal(raw) else {
            panic!("tiene que ser un bloqueo");
        };
        assert!(reason.contains("$(id)"), "{}", reason);
        assert!(reason.contains("`whoami`"), "{}", reason);
        assert!(reason.contains("\"comillas\""), "{}", reason);
    }

    #[test]
    fn a_non_ascii_reason_survives_intact() {
        let raw = "blocked\nFaltan las credenciales de producción — 需要密钥 · ключ";
        let Some(Signal::Blocked { reason }) = parse_signal(raw) else {
            panic!("tiene que ser un bloqueo");
        };
        assert_eq!(reason, "Faltan las credenciales de producción — 需要密钥 · ключ");
    }

    #[test]
    fn an_oversized_reason_is_cut_at_a_character_boundary() {
        // Un motivo de CJK al limite es el caso que parte un multibyte si se
        // corta por bytes a pelo: cada ideograma son 3 bytes, asi que el tope
        // de 2 KB no cae en frontera de caracter.
        let long: String = "需".repeat(MAX_REASON_BYTES);
        let raw = format!("blocked\n{}", long);
        let Some(Signal::Blocked { reason }) = parse_signal(&raw) else {
            panic!("tiene que ser un bloqueo");
        };
        assert!(reason.len() <= MAX_REASON_BYTES, "{} bytes", reason.len());
        // Lo que se conserva sigue siendo UTF-8 valido y son ideogramas enteros:
        // si se hubiera cortado a medias, esto no seria ni una cadena.
        assert!(reason.chars().all(|c| c == '需'));
        assert!(!reason.is_empty());
    }

    #[test]
    fn the_blocked_command_does_not_let_the_shell_expand_the_reason() {
        // El motivo lo redacta Claude y llevara backticks y rutas. Con `echo
        // "..."` el shell expandiria `$(...)` de ese texto ANTES de escribirlo,
        // ejecutando lo que la sesion solo queria citar. El heredoc con el
        // delimitador entrecomillado no expande nada.
        let cmd = signal_cmd(&a_state(), "%17", &Signal::Blocked { reason: String::new() });
        assert!(cmd.contains(&format!("<<'{}'", SIGNAL_HEREDOC_TAG)), "{}", cmd);
        assert!(cmd.contains("\nblocked\n"), "{}", cmd);
        // Y el verbo de `done` sigue yendo por el camino simple de siempre.
        let done = signal_cmd(&a_state(), "%17", &Signal::Done);
        assert!(done.contains("echo done >"), "{}", done);
    }

    #[test]
    fn the_reason_cannot_close_the_heredoc_by_talking_about_files() {
        // Un heredoc acaba en la linea que sea EXACTAMENTE el delimitador. Con
        // `EOF` bastaba con que el motivo dijera "termina el fichero con EOF" en
        // su propia linea para cerrarlo antes de tiempo: el motivo se cortaba ahi
        // y lo que viniera detras se quedaba suelto en la shell como comandos.
        // MEDIDO ejecutandolo en bash antes de cambiar el delimitador.
        let cmd = signal_cmd(&a_state(), "%17", &Signal::Blocked { reason: String::new() });
        assert!(!cmd.contains("<<'EOF'"), "{}", cmd);
        // El delimitador no puede ser algo que se teclee al explicar un bloqueo.
        assert!(SIGNAL_HEREDOC_TAG != "EOF");
        assert!(SIGNAL_HEREDOC_TAG.starts_with("CKAN"), "{}", SIGNAL_HEREDOC_TAG);
        // Y el fichero que la sesion acabe escribiendo se sigue leyendo igual,
        // con el motivo que hablaba de EOF ya dentro.
        let raw = "blocked\nI tried to end the file with\nEOF\n";
        let Some(Signal::Blocked { reason }) = parse_signal(raw) else {
            panic!("no se leyo el bloqueo");
        };
        assert_eq!(reason, "I tried to end the file with EOF");
    }

    #[test]
    fn the_signal_file_name_never_leaves_its_directory() {
        // El pane_id viene de tmux, pero se usa como nombre de fichero: si algo
        // que no sea alfanumerico llegara a la ruta, un id con `../` escribiria
        // fuera del directorio de senales.
        let state = a_state();
        let p = signal_path(&state, "%17/../../etc/passwd");
        assert_eq!(p.parent(), Some(signal_dir(&state).as_path()));
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("17etcpasswd"));
    }
}

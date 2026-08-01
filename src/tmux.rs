//! Todo lo que sabe hablar con tmux.
//!
//! AVISO: la deteccion de estado se apoya en el titulo que Claude Code escribe
//! en el pane. Es formato de presentacion, no una API estable: si cambia en una
//! version futura, todo cae a la columna equivocada. Los patrones estan
//! aislados aqui abajo para que retocarlos sea una linea.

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
const SIGNAL_DIR: &str = "signals";

/// Lo que una sesion puede senalizar para cerrar el modo continuous.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Termino el trabajo de verdad.
    Done,
    /// No puede seguir sin ti (una credencial, una decision, un comando
    /// interactivo). Sin esta salida, una sesion bloqueada se queda recibiendo
    /// "continua" en bucle sin que nadie pueda avanzar.
    Blocked,
}

/// Directorio donde las sesiones dejan sus senales. Mismo criterio que el
/// board: respeta XDG_STATE_HOME y cae a ~/.local/state.
pub fn signal_dir() -> std::path::PathBuf {
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(x) if !x.is_empty() => std::path::PathBuf::from(x),
        _ => {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            let mut p = std::path::PathBuf::from(home);
            p.push(".local/state");
            p
        }
    };
    base.join("ckan").join(SIGNAL_DIR)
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
pub fn signal_path(pane_id: &str) -> std::path::PathBuf {
    signal_dir().join(signal_name(pane_id))
}

/// Lee la senal que haya dejado un pane, si la hay.
pub fn read_signal(pane_id: &str) -> Option<Signal> {
    let raw = std::fs::read_to_string(signal_path(pane_id)).ok()?;
    match raw.trim() {
        "done" => Some(Signal::Done),
        "blocked" => Some(Signal::Blocked),
        // Contenido que no reconocemos: lo ignoramos en vez de adivinar. Mejor
        // seguir dando nudges que apagar el modo por un fichero corrupto.
        _ => None,
    }
}

/// Borra la senal de un pane. La consumimos al actuar sobre ella para que una
/// senal vieja no vuelva a cerrar el modo la proxima vez que lo actives.
pub fn clear_signal(pane_id: &str) {
    let _ = std::fs::remove_file(signal_path(pane_id));
}

/// El comando que le pedimos a la sesion que ejecute para senalizar. Va dentro
/// del mensaje de "continua", asi que tiene que ser una linea que funcione tal
/// cual en cualquier shell.
pub fn signal_cmd(pane_id: &str, sig: Signal) -> String {
    let word = match sig {
        Signal::Done => "done",
        Signal::Blocked => "blocked",
    };
    format!(
        "mkdir -p {dir} && echo {word} > {path}",
        dir = signal_dir().display(),
        path = signal_path(pane_id).display(),
    )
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
    let fmt = "#{pane_id}\t#{session_name}:#{window_index}.#{pane_index}\t#{window_name}\t#{pane_current_command}\t#{pane_title}";
    let raw = match tmux(&["list-panes", "-a", "-F", fmt]) {
        Some(r) => r,
        None => return Vec::new(),
    };

    let mut panes = Vec::new();
    for line in raw.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 5 {
            continue;
        }
        let (id, loc, window, _cmd, title) = (f[0], f[1], f[2], f[3], f[4]);
        // Detectamos por la marca del titulo, no por el comando: asi funciona
        // tanto con `claude` directo como bajo un wrapper (claude-guard.sh, cg).
        if !looks_like_claude(title) {
            continue;
        }

        let first = title.chars().next().unwrap_or(' ');
        let state = if is_busy_mark(first) {
            State::Working
        } else if first == IDLE_MARK {
            State::Waiting
        } else {
            // Titulo sin marca reconocible. Lo tratamos como que te espera:
            // preferimos un falso "revisa esto" a esconder trabajo parado.
            State::Waiting
        };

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
        });
    }
    panes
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

/// Escribe texto en un pane Y manda Enter. Mandamos el texto literal (`-l`) y
/// el Enter como pulsacion aparte para que no se interprete el propio texto.
///
/// Sirve para hablar con una sesion YA VIVA, que es donde funciona: hay prompt
/// esperando y nadie compite por las pulsaciones. NO sirve para darle el
/// contexto inicial a una sesion recien creada — ahi Claude puede estar en el
/// dialogo de confianza, que se traga el texto y contesta al Enter; eso va en el
/// `argv` (ver `split_pane`).
pub fn send_line(pane_id: &str, text: &str) {
    let _ = tmux(&["send-keys", "-t", pane_id, "-l", text]);
    let _ = tmux(&["send-keys", "-t", pane_id, "Enter"]);
}

/// Abre un pane nuevo en la ventana ACTUAL, con `cwd` como directorio de
/// trabajo, y devuelve su `pane_id`.
///
/// `-P -F '#{pane_id}'` no es un adorno: sin pedirle a tmux que imprima el id
/// del pane que acaba de crear habria que adivinar cual es de la lista, y eso es
/// una carrera — otro pane creado en el mismo instante (o el propio Claude aun
/// sin escribir su titulo) daria el id equivocado, y el registro story<->pane
/// apuntaria a la sesion de otro.
///
/// `-d` es OBLIGATORIO y esta MEDIDO: sin el, tmux deja el foco en el pane
/// nuevo. Se creia lo contrario (que `split-window` no movia el foco) y al
/// ejecutarlo resulto ser falso — el tablero desaparecia de la vista justo
/// cuando el usuario tiene que comprobar que la tarjeta se ha movido. El foco se
/// queda donde estaba; para saltar al pane ya existe la tecla de siempre.
///
/// Split en la ventana actual y no ventana nueva: el sentido de ckan es ver a
/// Claude trabajando AL LADO del tablero; una ventana nueva esconderia el pane.
///
/// `args` son los argumentos del propio `cmd`, y viajan en su `argv`. Que sean
/// una lista y no un string pegado es lo que hace segura la llamada: tmux
/// documenta que `split-window` con el comando en VARIOS argumentos lo ejecuta
/// DIRECTAMENTE, sin `sh -c`, y esta MEDIDO — un argumento con `$(id)`,
/// backticks, comillas, acentos y emoji llega al proceso byte a byte, sin que el
/// shell lo toque. Con el comando en un solo argumento tmux si mete `sh -c` por
/// medio y ese mismo texto se ejecutaria.
///
/// Por aqui va el contexto inicial de la sesion, y no por `send_line`: al
/// arrancar, Claude puede estar en su dialogo de confianza ("Is this a project
/// you trust?"), que se come el texto entero y responde al Enter. En el `argv`
/// no hay carrera que ganar — el proceso nace con el mensaje puesto.
pub fn split_pane(cwd: &str, cmd: &str, args: &[&str]) -> Option<String> {
    let mut argv = vec![
        "split-window",
        "-d",
        "-c",
        cwd,
        "-P",
        "-F",
        "#{pane_id}",
        cmd,
    ];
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
pub fn pane_exists(pane_id: &str) -> Option<bool> {
    Some(list_pane_ids()?.iter().any(|id| id == pane_id))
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

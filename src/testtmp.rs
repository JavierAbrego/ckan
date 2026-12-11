//! La raiz UNICA de los temporales de la suite.
//!
//! Antes cada test se inventaba su propio prefijo bajo `/tmp` —21 sitios en seis
//! modulos, 16 familias distintas MEDIDAS en disco— y nadie los recogia: 6.324
//! directorios acumulados, el 92% de todo `/tmp`, con el disco al 57%. Un entorno
//! que se queda sin espacio produce ROJOS QUE NO SON DEFECTOS, y eso envenena
//! cualquier medicion posterior.
//!
//! Aqui todo cuelga de UNA raiz por proceso, `/tmp/ckan-tests-<pid>/`, y las
//! familias pasan a ser SUBDIRECTORIOS suyos.
//!
//! # Por que el PID y no un timestamp
//!
//! El discriminante tiene que separar DOS `cargo test` SIMULTANEOS. Un timestamp
//! no sirve: dos procesos que arrancan en el mismo segundo comparten el valor y
//! se pisarian la raiz. El PID es unico entre procesos vivos por definicion, y
//! ademas es lo que permite al barrido saber si un dueño sigue vivo.
//!
//! # Por que la limpieza tiene DOS mitades
//!
//! Hacen falta las dos, porque ninguna cubre lo que cubre la otra:
//!
//! 1. `Drop` de cada `Scratch` borra lo suyo al terminar el test. No basta: el
//!    `Drop` de un `static` NO CORRE NUNCA, asi que la RAIZ no la recoge nadie, y
//!    un test que PANICA puede saltarse el desmontaje de su propio guarda.
//! 2. El barrido del ARRANQUE SIGUIENTE recoge las raices que quedaron huerfanas
//!    por lo anterior. Es la unica mitad que puede limpiar lo que un panic dejo.
//!
//! # Que borra el barrido, y sobre todo que NO
//!
//! Solo raices que cumplen **las dos** condiciones: llevan el prefijo `ckan-tests-`
//! Y su PID esta MUERTO. Nunca un comodin amplio sobre `/tmp` —ese patron ya
//! costo un aviso de seguridad en este proyecto— y nunca los temporales viejos:
//! los 6.324 que ya estaban son del USUARIO, borrarlos es irreversible y quedo
//! decidido que no se tocan. Sus nombres (`ckan-wt-tests-…`, `ckan-pub-gh-…`) no
//! casan con el prefijo nuevo, asi que el barrido no puede alcanzarlos; si se
//! llevara uno seria un DEFECTO, no una mejora.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// El prefijo del esquema NUEVO. Deliberadamente distinto de todas las familias
/// viejas (`ckan-wt-tests-`, `ckan-gh-tests-`, `ckan-pub-gh-`…) para que el
/// barrido no pueda alcanzarlas ni por accidente: lo que no lleva este prefijo
/// exacto no lo creo este modulo y no se borra.
const ROOT_PREFIX: &str = "ckan-tests-";

/// Contador de scratches del proceso. Da el sufijo que hace unico cada
/// directorio dentro de una misma familia, que es lo que permite que dos tests
/// en PARALELO pidan el mismo nombre sin pisarse.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// La raiz del proceso, calculada UNA vez. `OnceLock` y no un `lazy_static`
/// porque no se admiten dependencias nuevas, tampoco de desarrollo.
static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// La raiz de ESTE proceso, creandola —y barriendo las ajenas muertas— la
/// primera vez que alguien la pide.
///
/// El barrido va aqui dentro y no en un `main` de test porque la suite no tiene
/// un punto de entrada propio: cada binario de test arranca por su cuenta, y
/// este `OnceLock` es el unico sitio por el que pasan todos exactamente una vez.
pub fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("{}{}", ROOT_PREFIX, std::process::id()));
        // El barrido ANTES de crear la propia: asi una raiz que quedo de una
        // ejecucion anterior con el MISMO pid reciclado por el sistema se va
        // como huerfana en vez de mezclarse con la de ahora.
        sweep_dead_roots(&std::env::temp_dir(), std::process::id());
        let _ = std::fs::create_dir_all(&root);
        root
    })
}

/// Barre las raices del esquema nuevo cuyo dueño ya no existe.
///
/// `own_pid` no se toca NUNCA aunque el nombre case: es la raiz de quien esta
/// barriendo, y su proceso esta vivo por definicion.
///
/// Aparte de `root()` y con el directorio por parametro para que un test pueda
/// medirlo sobre un `/tmp` de mentira: comprobar el barrido sobre el `/tmp` de
/// verdad significaria fabricar basura en el entorno del usuario.
fn sweep_dead_roots(tmp: &Path, own_pid: u32) {
    let Ok(entries) = std::fs::read_dir(tmp) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        // Prefijo EXACTO del esquema nuevo. Lo que no case queda intacto, y eso
        // incluye a proposito las 16 familias viejas del usuario.
        let Some(pid) = name.strip_prefix(ROOT_PREFIX) else {
            continue;
        };
        // El resto tiene que ser un PID y NADA MAS. Sin esto, un
        // `ckan-tests-1234-loquesea` entraria al barrido, y ese nombre no lo
        // genera este modulo: si existe, es de otro y no se toca.
        let Ok(pid) = pid.parse::<u32>() else { continue };
        if pid == own_pid || is_alive(pid) {
            continue;
        }
        // Ruta EXACTA construida desde la entrada leida, sin comodines.
        let _ = std::fs::remove_dir_all(e.path());
    }
}

/// Si el proceso sigue vivo. `/proc/<pid>` porque no hay dependencias que
/// gastar y en Linux —el entorno de esta suite— es la respuesta directa.
///
/// Ante la duda se responde VIVO: equivocarse por ahi solo deja un directorio
/// para la vuelta siguiente, mientras que equivocarse al reves borraria algo de
/// un proceso que esta trabajando.
fn is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

/// Una lectura de socket que NO confunde "me han interrumpido" con "se acabo".
///
/// EL SEGUNDO FLAKY DE ESTA RONDA, y es de los fixtures, no del producto. Los
/// servidores de mentira de la suite leian con `sock.read(..).unwrap_or(0)`, y
/// un `0` significa FIN DE FLUJO: ante un `EINTR` —una lectura interrumpida por
/// una señal, que es lo NORMAL cuando el proceso tiene muchos hilos y el
/// planificador va justo— el servidor daba la peticion por terminada, contestaba
/// a medias o cerraba, y el producto veia una conexion perdida.
///
/// MEDIDO: con la suite a 24 hilos sobre 12 nucleos,
/// `a_slow_but_healthy_jira_still_gets_the_card_moved_and_commented` fallaba con
/// `io: Interrupted system call (os error 4)` y `0 GET, 0 POST`. Aislado y sin
/// carga, 0 fallos en 20 pasadas: el fallo no estaba en lo que el test mide sino
/// en como su fixture lee.
///
/// Un fixture mal escrito que parece un fallo del codigo ya ha costado OCHO
/// rondas en este proyecto, y la unica defensa es cerrar la raiz en vez de
/// documentar la trampa. Por eso vive AQUI y no copiada en cada modulo: los
/// cuatro servidores de la suite tenian el mismo defecto, y arreglar solo el que
/// se vio fallar seria arreglar la instancia y dejar la clase.
///
/// Y LA CLASE NO ACABA AQUI: esto arregla los fixtures, o sea NUESTRO lado del
/// cable. El cliente de verdad tenia el mismo agujero y por el salia el mismo
/// `os error 4`, pero convertido en `lost contact with …` en la barra del
/// usuario. Lo cierra `jira::Uninterrupted`, que es este mismo reintento puesto
/// en el transporte de `ureq`. Arreglar solo esta mitad habria dejado el defecto
/// vivo justo en el codigo que se ejecuta en produccion.
///
/// `EINTR` se reintenta; cualquier otro error si es el final.
pub fn read_uninterrupted(sock: &mut impl std::io::Read, buf: &mut [u8]) -> usize {
    loop {
        match sock.read(buf) {
            Ok(n) => return n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return 0,
        }
    }
}

/// Un servidor de tmux PROPIO Y DESECHABLE, con una sesion en la que crear
/// ventanas.
///
/// # POR QUE UN SERVIDOR PROPIO (`-L`) Y NO UNA SESION MAS
///
/// Porque lo que se mide con el es un `new-window` DE VERDAD, y un `new-window`
/// sin `-t` desde un proceso sin `$TMUX` cae en la SESION ACTIVA DEL SERVIDOR POR
/// DEFECTO — que es la del usuario. MEDIDO con dos sesiones en un servidor de
/// prueba: la ventana fue a parar a la ultima creada, no a la que el test acababa
/// de preparar. Con socket propio no hay nada del usuario que tocar, y ademas el
/// test puede contar panes y ventanas sin que las sesiones de trabajo entren en
/// la cuenta.
///
/// Lleva su nombre de socket, LA RUTA EXACTA de ese socket y la SESION en la que
/// crear ventanas.
///
/// # EL DESTINO ES UNA SESION, Y ESO ESTA MEDIDO
///
/// El campo `window` de antes guardaba un `pane_id` (`%0`) porque
/// `split-window -t %0` lo acepta. `new-window` NO: contesta literalmente
/// `can't specify pane here`, y con una ventana (`w:0` o `@0`) contesta
/// `create window failed: index 0 in use`, porque para `new-window` un destino
/// con indice significa "crea LA VENTANA EN ESE INDICE". El unico destino que
/// significa "crea una ventana en este sitio" es LA SESION, y ademas **con los
/// dos puntos** (`w:`): el nombre pelado es ambiguo y tmux lo resuelve primero
/// como ventana. Por eso el campo que viaja al producto es `session` y ya trae
/// los dos puntos puestos.
///
/// La ruta se guarda AL CREARLO y se la pregunta al propio tmux
/// (`#{socket_path}`) en vez de componerse a mano con el uid: componer una ruta
/// para BORRAR en ella es como se acaba borrando donde no toca, y aqui el
/// directorio (`/tmp/tmux-<uid>/`) es compartido.
///
/// # SE RECOGE SOLO, EN `Drop`, y no con una llamada al final del test
///
/// Porque una asercion que falla CORTA EL TEST AHI MISMO: con la limpieza
/// escrita al final, cada rojo dejaba un servidor vivo y un socket en un
/// directorio COMPARTIDO. Y no es teorico — MEDIDO: tras las pasadas de
/// mutacion de una ronda quedaron dos, `ckan-t15-clickpath-…` y
/// `ckan-t15-idempotent-…`, que hubo que retirar a mano.
///
/// Cerrar la raiz es mejor que documentar la trampa: con el `Drop`, olvidarse
/// de limpiar es INEXPRESABLE y el orden de las aserciones deja de importar.
///
/// # POR QUE VIVE AQUI Y NO EN `app.rs`
///
/// Porque lo necesitan DOS modulos: el click-path de `app.rs` y la sonda del
/// no-disparo de `orchestrator.rs`, que llama a `prepare_deploy` directamente.
/// Copiarlo seria duplicar la unica parte que BORRA en un directorio compartido,
/// y una copia que se olvide del socket deja basura en el `/tmp` del usuario.
pub struct DisposableServer {
    pub socket: String,
    socket_path: PathBuf,
    /// LA SESION en la que el producto crea sus ventanas, EN SU FORMA
    /// INEQUIVOCA — con los dos puntos finales (`w:`).
    ///
    /// Los dos puntos NO son un adorno, y esto esta MEDIDO. Un `-t w` pelado es
    /// AMBIGUO: tmux lo resuelve primero como VENTANA llamada `w`, y como la
    /// ventana 0 de la sesion se llama asi por defecto en cuanto alguien la
    /// renombra, `new-window -t w` contesta `create window failed: index 0 in
    /// use` — o sea que ckan no abriria nada y el usuario veria "could not open
    /// the tmux window" sin ninguna causa visible. Con `w:` tmux sabe que se le
    /// habla de la SESION y crea la ventana en el primer indice libre.
    ///
    /// Se guarda ya con los dos puntos en vez de pegarselos en cada uso porque
    /// *cerrar la raiz es mejor que documentar la trampa*: asi el unico valor que
    /// existe es el bueno y nadie puede componer el ambiguo por descuido.
    pub session: String,
}

impl DisposableServer {
    /// Cuantos panes tiene AHORA MISMO, preguntandole a el y no al servidor por
    /// defecto: contar en el de al lado daria los panes del usuario.
    pub fn panes(&self) -> usize {
        self.count(&["list-panes", "-a", "-F", "#{pane_id}"])
    }

    /// Cuantas VENTANAS tiene ahora mismo.
    pub fn windows(&self) -> usize {
        self.count(&["list-windows", "-a", "-F", "#{window_id}"])
    }

    /// Cuantos panes tiene LA PRIMERA VENTANA de la sesion — la del tablero.
    ///
    /// ES ESTA Y NO `panes()` la cuenta que distingue una ventana nueva de un
    /// split, y la confusion entre las dos ya me costo un rojo: `panes()` cuenta
    /// TODO el servidor (`list-panes -a`), asi que sube igual con un split que con
    /// una ventana nueva —las dos anaden un pane— y no separa las poblaciones.
    ///
    /// Lo que el usuario pidio es que SU ventana no se parta, y eso solo se mide
    /// contando los panes DE ESA ventana: con `split-window` sube a 2, con
    /// `new-window` se queda en 1.
    pub fn panes_in_the_first_window(&self) -> usize {
        // `session` ya trae los dos puntos, asi que aqui solo va el indice.
        let target = format!("{}0", self.session);
        self.count(&["list-panes", "-t", &target, "-F", "#{pane_id}"])
    }

    /// Los NOMBRES de las ventanas, en el orden en que tmux las lista.
    ///
    /// Los nombres y no solo la cuenta porque el criterio del usuario es poder
    /// IDENTIFICAR la ventana de una story de un vistazo, y eso solo se mide
    /// leyendo como se llama.
    pub fn window_names(&self) -> Vec<String> {
        std::process::Command::new("tmux")
            .args(["-L", &self.socket, "list-windows", "-a", "-F", "#{window_name}"])
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// EL COMANDO CON EL QUE ARRANCO CADA PANE, tal y como lo guarda tmux.
    ///
    /// Es la unica forma de leer LO QUE EL PRODUCTO LE MANDO A LA SESION sin
    /// depender de que dentro del pane haya un Claude de verdad: el contexto viaja
    /// en el `argv` de `claude`, y `#{pane_start_command}` es ese `argv`.
    ///
    /// Se lee de TMUX y no del `String` que compuso el producto a proposito: un
    /// test que llama a `context_msg` y compara con lo que espera mide la funcion,
    /// no la cadena. Si alguien quitara la llamada de `open_pane`, ese test
    /// seguiria verde y el pane recibiria otra cosa.
    pub fn pane_start_commands(&self) -> Vec<String> {
        std::process::Command::new("tmux")
            .args([
                "-L",
                &self.socket,
                "list-panes",
                "-a",
                "-F",
                "#{pane_start_command}",
            ])
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// EL INDICE DE LA VENTANA ACTIVA de la sesion del test.
    ///
    /// Es como se mide que el foco NO salta: se lee antes y despues de la accion y
    /// tiene que ser el mismo. Se le pregunta a la SESION del test (`-t`), no al
    /// servidor a secas, porque sin destino la respuesta seria la de otra sesion.
    pub fn active_window(&self) -> Option<String> {
        let out = std::process::Command::new("tmux")
            .args([
                "-L",
                &self.socket,
                "display-message",
                "-t",
                &self.session,
                "-p",
                "#{window_index}",
            ])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            return None;
        }
        Some(s)
    }

    /// LO QUE SE VE EN UN PANE de ESTE servidor, en una sola cadena.
    ///
    /// Es como se lee lo que el producto ESCRIBIO de verdad en la sesion, en vez
    /// de comparar contra el `String` que compuso: *un test que llama a la ultima
    /// funcion de una cadena no mide la cadena*. Si alguien quitara la llamada a
    /// `send_line_on`, un test que mirara el `String` seguiria verde y el pane no
    /// recibiria nada.
    ///
    /// `-J` junta las lineas que tmux partio por el ancho del pane: el mensaje que
    /// se manda es UNA linea larga y sin esto habria que buscar sus trozos.
    ///
    /// Se pregunta SIEMPRE con `-L` a este servidor. Capturar sin socket leeria un
    /// pane de la sesion del usuario, que es lo que el servidor desechable existe
    /// para no tocar.
    pub fn pane_text(&self, pane_id: &str) -> String {
        std::process::Command::new("tmux")
            .args(["-L", &self.socket, "capture-pane", "-p", "-J", "-t", pane_id])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    /// LOS IDS de los panes de este servidor, en el orden en que tmux los lista.
    pub fn pane_ids(&self) -> Vec<String> {
        std::process::Command::new("tmux")
            .args(["-L", &self.socket, "list-panes", "-a", "-F", "#{pane_id}"])
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// El destino que viaja al producto: socket y SESION.
    pub fn target(&self) -> (&str, &str) {
        (&self.socket, &self.session)
    }

    fn count(&self, args: &[&str]) -> usize {
        std::process::Command::new("tmux")
            .args(["-L", &self.socket])
            .args(args)
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count()
            })
            .unwrap_or(0)
    }
}

impl Drop for DisposableServer {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
        // EL SOCKET SOBREVIVE AL `kill-server` —comprobado— asi que se retira
        // por la ruta EXACTA que tmux dijo. Nunca con comodin: ese directorio
        // es compartido, y un barrido con `*` sobre un directorio compartido no
        // es limpieza, es una apuesta.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Un servidor de tmux PROPIO Y DESECHABLE, con una sesion en la que crear
/// ventanas.
///
/// `None` si no hay tmux utilizable: el test que lo pide se salta entero en vez
/// de fallar por el entorno.
pub fn disposable_tmux_server(name: &str) -> Option<DisposableServer> {
    use std::process::Command;
    let socket = format!("ckan-t15-{}-{}", name, std::process::id());
    // El nombre PELADO para crearla, y el que se guarda lleva los dos puntos: ver
    // `DisposableServer::session`.
    let name_of_session = "w";
    let session = format!("{}:", name_of_session);
    let ok = Command::new("tmux")
        .args(["-L", &socket, "-f", "/dev/null", "new-session", "-d", "-s", name_of_session])
        .args(["-x", "80", "-y", "24"])
        .output()
        .ok()?;
    if !ok.status.success() {
        return None;
    }
    // LA RUTA DEL SOCKET, preguntada a tmux: es lo que hay que retirar despues,
    // y sobrevive al `kill-server`.
    let path = Command::new("tmux")
        .args(["-L", &socket, "display-message", "-p", "#{socket_path}"])
        .output()
        .ok()?;
    let socket_path = PathBuf::from(String::from_utf8_lossy(&path.stdout).trim().to_string());
    // La sesion tiene que haber nacido CON SU PANE. Es la linea base de todas las
    // cuentas del test —el tablero, en la vida real— y sin ella un "los panes no
    // subieron" no distinguiria una ventana nueva de un servidor a medio arrancar.
    let out = Command::new("tmux")
        .args(["-L", &socket, "list-panes", "-t", &session, "-F", "#{pane_id}"])
        .output()
        .ok()?;
    let base_pane = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if base_pane.is_empty() || socket_path.as_os_str().is_empty() {
        let _ = Command::new("tmux")
            .args(["-L", &socket, "kill-server"])
            .output();
        return None;
    }
    Some(DisposableServer {
        socket,
        socket_path,
        session,
    })
}

/// Un directorio desechable dentro de la raiz del proceso, que se borra solo.
///
/// El nombre lleva la FAMILIA que lo pidio, para que lo que quede tras un panic
/// se pueda atribuir a un test mirando el disco.
pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    /// Un scratch nuevo bajo `<raiz>/<family>-<n>`.
    ///
    /// El contador va aparte del nombre de familia porque varios tests de la
    /// misma familia corren EN PARALELO: sin el, dos hilos se llevarian el mismo
    /// directorio y el que primero terminara borraria el del otro a mitad.
    pub fn new(family: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = root().join(format!("{}-{}", family, n));
        // Un `remove` previo por si el pid se reciclo y la raiz sobrevivio: el
        // test tiene que empezar sobre un directorio vacio.
        let _ = std::fs::remove_dir_all(&path);
        let _ = std::fs::create_dir_all(&path);
        Self { path }
    }

    /// Como `new` pero SIN crear el directorio: solo reserva el nombre.
    ///
    /// Lo piden los tests que miden que algo NO escribe en disco. Ahi el
    /// directorio tiene que NO EXISTIR al empezar, porque el fallo que cazan es
    /// precisamente que aparezca de la nada; con `new` el fixture crearia justo
    /// lo que el test dice que nadie crea, y pasaria a medir su propio montaje.
    ///
    /// El `Drop` sigue siendo el mismo: si el test acaba creandolo —que es lo que
    /// varios de ellos hacen despues— se recoge igual.
    pub fn reserved(family: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = root().join(format!("{}-{}", family, n));
        let _ = std::fs::remove_dir_all(&path);
        Self { path }
    }

    /// La ruta del scratch. Prestada y no movida: el borrado va atado al guarda,
    /// asi que quedarse la ruta sin el guarda dejaria basura.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Una ruta DENTRO del scratch.
    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }

    /// Suelta el guarda y se queda con la ruta: el directorio vive lo que viva el
    /// PROCESO, no lo que viva un test.
    ///
    /// Es para lo que de verdad es del proceso —los `gh` de mentira, que se
    /// escriben una vez en un `OnceLock` y los ejecutan tests que corren en
    /// cualquier momento—, donde recoger el directorio al salir del `get_or_init`
    /// borraria los scripts justo antes de usarlos.
    ///
    /// No es una fuga: sigue colgando de la raiz del proceso, que el arranque
    /// siguiente barre entera. Lo que se renuncia es al borrado TEMPRANO, no al
    /// borrado. El nombre lo dice —`kept`, guardado— porque un nombre que no
    /// mienta sobre su efecto es la unica defensa contra que alguien lo use para
    /// lo que no es.
    pub fn into_kept(self) -> PathBuf {
        let path = self.path.clone();
        // Sin `Drop`: es justo lo que esta funcion viene a evitar.
        std::mem::forget(self);
        path
    }
}

/// Para que un `Scratch` se use donde antes iba la ruta pelada, que es como
/// estan escritos los tests que se migran. Lo que cambia respecto a devolver un
/// `PathBuf` es que aqui SIEMPRE hay alguien que borra.
impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // La primera mitad de la limpieza. La segunda —el barrido del arranque
        // siguiente— existe porque ESTA no corre cuando un test panica.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un `/tmp` de mentira para medir el barrido sin fabricar basura en el del
    /// usuario. Cuelga de la raiz de verdad, asi que se recoge con ella.
    fn fake_tmp(name: &str) -> Scratch {
        Scratch::new(name)
    }

    #[test]
    fn the_root_carries_the_pid_so_two_suites_do_not_collide() {
        // El PID es EL discriminante, y la razon es que un timestamp no separa
        // dos procesos que arrancan en el mismo segundo.
        let r = root();
        let name = r
            .file_name()
            .and_then(|n| n.to_str())
            .expect("the root has a name");
        assert_eq!(
            name,
            format!("{}{}", ROOT_PREFIX, std::process::id()),
            "the root has to name its owner"
        );
        assert!(r.is_dir(), "and it has to exist on disk: {:?}", r);
    }

    #[test]
    fn every_scratch_hangs_from_the_one_root() {
        // Lo que esta tarea cierra: que ninguna familia se cuelgue de `/tmp`
        // directamente. Dos familias distintas, las dos DENTRO de la raiz.
        let a = Scratch::new("fam-a");
        let b = Scratch::new("fam-b");
        assert_eq!(a.path().parent(), Some(root()), "{:?}", a.path());
        assert_eq!(b.path().parent(), Some(root()), "{:?}", b.path());
        assert_ne!(a.path(), b.path(), "two scratches must not share a path");
    }

    #[test]
    fn two_scratches_of_the_same_family_get_different_directories() {
        // El caso que rompe con tests en PARALELO: misma familia, dos hilos. Sin
        // el contador los dos se llevarian la misma ruta y el primer `Drop`
        // borraria el directorio del otro a mitad de su test.
        let a = Scratch::new("same");
        let b = Scratch::new("same");
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir() && b.path().is_dir());
    }

    #[test]
    fn a_scratch_cleans_up_after_itself() {
        let p = {
            let s = Scratch::new("drop-me");
            let p = s.path().to_path_buf();
            std::fs::write(s.join("f"), "x").expect("the scratch is writable");
            assert!(p.is_dir());
            p
        };
        assert!(!p.exists(), "the guard must take its directory with it");
    }

    #[test]
    fn the_sweep_takes_the_dead_root_and_leaves_the_live_one() {
        // LA SONDA DE CONTROL del barrido: una prueba negativa sin control no
        // prueba nada. Si el barrido no hiciera NADA, la mitad "el muerto
        // desaparece" fallaria; si borrara de mas, fallaria la del vivo.
        let tmp = fake_tmp("sweep-control");

        // Un PID VIVO de verdad: el nuestro.
        let live = tmp.join(format!("{}{}", ROOT_PREFIX, std::process::id()));
        // Y uno MUERTO. Se busca uno libre de verdad en vez de inventarlo: un
        // numero alto al azar podria estar en uso y el test mediria otra cosa.
        let dead_pid = a_dead_pid();
        let dead = tmp.join(format!("{}{}", ROOT_PREFIX, dead_pid));
        for d in [&live, &dead] {
            std::fs::create_dir_all(d).expect("the fixture has to exist before it is measured");
        }

        // El barrido corre con un pid propio que NO es ninguno de los dos, para
        // que lo que salve al vivo sea que esta VIVO y no que sea el del barrido.
        sweep_dead_roots(tmp.path(), 1);

        assert!(!dead.exists(), "the dead root had to go: {:?}", dead);
        assert!(live.exists(), "the LIVE root must survive: {:?}", live);
    }

    #[test]
    fn the_sweep_never_touches_the_old_families() {
        // La decision firme del proyecto: los 6.324 temporales viejos son del
        // USUARIO y NO SE BORRAN. Aqui se mide con los nombres REALES de las
        // familias medidas en disco, todos con un pid MUERTO —o sea, lo unico
        // que los salva es que su nombre no case con el prefijo nuevo.
        let tmp = fake_tmp("old-families");
        let dead = a_dead_pid();
        let olds = [
            format!("ckan-wt-tests-{}", dead),
            format!("ckan-gh-tests-{}", dead),
            format!("ckan-orch-reviews-{}", dead),
            format!("ckan-pub-tests-{}", dead),
            format!("ckan-pub-gh-{}", dead),
            format!("ckan-gh-cwd-{}", dead),
            format!("ckan-ui-repos-{}", dead),
            format!("ckan-app-start-{}-x", dead),
            format!("ckan-store-cursor-{}-ThreadId(2)", dead),
            "ckan-ui-tests".to_string(),
            "ckan-app-tests-ro".to_string(),
            // Y el caso limite: el prefijo nuevo pero con algo DETRAS del pid.
            // Ese nombre no lo genera este modulo, asi que es de otro.
            format!("{}{}-extra", ROOT_PREFIX, dead),
            // EL CASO QUE SALVABA EL RESTO POR ACCIDENTE: un nombre de PID PELADO,
            // sin prefijo ninguno. Todos los de arriba empiezan por letras, asi
            // que un barrido que se comiera el `strip_prefix` y probara a parsear
            // el nombre ENTERO los salvaria igual —el `parse::<u32>` de
            // "ckan-wt-tests-499999" da `Err`— y este test pasaria sin atar nada.
            // Con este, ese barrido borra un directorio ajeno con datos dentro.
            format!("{}", dead),
        ];
        for o in &olds {
            std::fs::create_dir_all(tmp.join(o)).expect("the fixture has to exist");
        }
        // SONDA DE CONTROL: uno del esquema NUEVO y muerto, que SI tiene que
        // irse. Sin el, un barrido que no hiciera nada pasaria este test entero.
        let mine = tmp.join(format!("{}{}", ROOT_PREFIX, dead));
        std::fs::create_dir_all(&mine).expect("the control has to exist");

        sweep_dead_roots(tmp.path(), std::process::id());

        for o in &olds {
            assert!(
                tmp.join(o).exists(),
                "the sweep must NOT touch the user's old temporaries: {}",
                o
            );
        }
        assert!(!mine.exists(), "but it does clean its own dead roots");
    }

    /// Un PID que seguro NO esta vivo. Se BUSCA en vez de inventarse: si se
    /// eligiera un numero al azar y resultara estar en uso, el test del barrido
    /// mediria el caso contrario al que dice medir.
    fn a_dead_pid() -> u32 {
        // Por encima del maximo habitual y hacia abajo hasta encontrar uno libre.
        for pid in (400_000..500_000).rev() {
            if !is_alive(pid) {
                return pid;
            }
        }
        panic!("no free pid to build the fixture with");
    }

    #[test]
    fn the_dead_pid_fixture_really_is_dead_and_the_live_one_alive() {
        // El fixture mal escrito que parece un fallo del codigo ya costo OCHO
        // rondas en este proyecto. Aqui se comprueba que las dos mitades de la
        // sonda de control son lo que dicen ser ANTES de fiarse de ella.
        assert!(is_alive(std::process::id()), "our own pid has to read alive");
        assert!(!is_alive(a_dead_pid()), "the dead fixture has to read dead");
    }

    #[test]
    fn the_session_target_is_unambiguous_even_when_a_window_shares_its_name() {
        // EL DESTINO DE `new-window` TIENE QUE SER INEQUIVOCO, y esto se descubrio
        // MIDIENDO, no leyendo: `-t w` a secas lo resuelve tmux primero como
        // VENTANA llamada `w`, y entonces contesta `create window failed: index 0
        // in use` — ckan no abre nada y el usuario lee "could not open the tmux
        // window" sin causa visible.
        //
        // El caso no es rebuscado: la ventana 0 se llama como su sesion en cuanto
        // alguien la renombra, que es justo lo que ESTA tarea hace con las suyas.
        //
        // SONDA DE CONTROL: se mide la forma ambigua Y la buena sobre el MISMO
        // servidor. Sin la ambigua, un `new-window` que funcionara siempre pasaria
        // este test sin atar nada.
        let Some(srv) = disposable_tmux_server("target-ambiguo") else {
            return;
        };
        // Se fabrica la colision: la ventana 0 pasa a llamarse como la sesion.
        let renamed = std::process::Command::new("tmux")
            .args(["-L", &srv.socket, "rename-window", "-t", &format!("{}0", srv.session), "w"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !renamed {
            return;
        }

        let open = |target: &str| {
            std::process::Command::new("tmux")
                .args(["-L", &srv.socket, "new-window", "-d", "-t", target])
                .args(["-n", "IK-4", "-c", "/tmp", "-P", "-F", "#{pane_id}", "sleep", "60"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };

        // LA FORMA AMBIGUA, que es la que habia: falla con la colision puesta.
        let ambiguous = open("w");
        // LA QUE EL FIXTURE ENTREGA (`w:`): tiene que funcionar igualmente.
        let unambiguous = open(&srv.session);
        let names = srv.window_names();
        drop(srv);

        assert!(
            !ambiguous,
            "sonda: `-t w` TIENE que fallar con una ventana llamada igual; si \
             empezara a funcionar, este test dejaria de proteger nada"
        );
        assert!(
            unambiguous,
            "el destino que el fixture entrega tiene que abrir la ventana: {:?}",
            names
        );
        assert!(
            names.iter().any(|n| n == "IK-4"),
            "y la ventana abierta es la nuestra: {:?}",
            names
        );
    }
}

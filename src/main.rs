mod api;
mod app;
mod config;
mod github;
mod jira;
mod jira_board;
mod jira_check;
mod orchestrator;
mod store;
mod transcript;
mod trust;
// Solo existe para la suite: es la raiz unica de los temporales de los tests, y
// en el binario de release no tiene nada que hacer. Sin el `cfg` seria codigo
// muerto y `cargo build --release` avisaria.
#[cfg(test)]
mod testtmp;
mod tmux;
mod ui;
mod worktree;

use app::{App, Jira, Mode};
use jira_board::{JiraBoard, ProjectLane};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::prelude::*;
use std::io;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(250);
const REFRESH: Duration = Duration::from_secs(2);

fn main() -> io::Result<()> {
    // El despacho de argumentos va ANTES de exigir tmux: los flags de linea de
    // comandos (diagnostico, ayuda, version) no necesitan terminal ni sesion.
    // Sin argumentos NO se toca nada y el arranque sigue siendo el de siempre,
    // que es lo que garantiza que `ckan` a secas se comporte igual que antes.
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Que tablero se pide. Solo la INTENCION: las stories se cargan mas abajo,
    // cuando ya se sabe que hay tmux y terminal. Al reves, un usuario fuera de
    // tmux esperaria a la red para que al final le dijeran que le falta tmux.
    let want_jira = match args.first().map(|a| a.as_str()) {
        Some("--jira") => {
            if args.len() > 1 {
                eprintln!(
                    "ckan: --jira takes no arguments; got: {}. Run ckan --help.",
                    args[1..].join(" ")
                );
                std::process::exit(1);
            }
            true
        }
        Some("--jira-check") => {
            // Solo se acepta un argumento posicional. Se aborta en vez de
            // seguir con el primero, que haria creer al usuario que su filtro se
            // aplico; y el mensaje dice que se aborta, no que se ignora algo.
            if args.len() > 2 {
                eprintln!(
                    "ckan: --jira-check takes at most one project; got extra argument(s): {}. Run ckan --help.",
                    args[2..].join(" ")
                );
                std::process::exit(1);
            }
            std::process::exit(jira_check::run(args.get(1).map(|s| s.as_str())));
        }
        Some("--help") | Some("-h") => {
            print_usage();
            std::process::exit(0);
        }
        Some("--version") | Some("-V") => {
            println!("ckan {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        // Cualquier otro flag se rechaza aqui en vez de caer al camino de la
        // TUI, que respondia con un mensaje sobre terminales que no tenia nada
        // que ver con lo que el usuario habia escrito.
        Some(other) if other.starts_with('-') => {
            eprintln!("ckan: unknown option: {}. Run ckan --help.", other);
            std::process::exit(1);
        }
        // Un argumento suelto sin guion tampoco es la TUI: es casi siempre un
        // flag mal escrito o un proyecto sin su `--jira-check` delante.
        Some(other) => {
            eprintln!(
                "ckan: unexpected argument: {}. Run ckan --help, or ckan --jira-check {} to check that project.",
                other, other
            );
            std::process::exit(1);
        }
        // Sin argumentos NO se toca nada: el tablero de sesiones de siempre.
        None => false,
    };

    if std::env::var("TMUX").is_err() {
        eprintln!("ckan must run inside tmux. Start a tmux session and run it there.");
        std::process::exit(1);
    }

    // $TMUX puede venir heredada en un shell sin terminal real (scripts, CI).
    // Sin esta comprobacion, enable_raw_mode falla con un error de sistema
    // criptico en vez de decir lo que pasa.
    if !std::io::IsTerminal::is_terminal(&io::stdout()) {
        eprintln!("ckan needs an interactive terminal: stdout is not one. Run it directly in a tmux pane, without redirecting output.");
        std::process::exit(1);
    }

    // Donde escribe ckan, resuelto UNA vez y aqui: es el unico sitio que lee el
    // entorno. Antes lo derivaban de `XDG_STATE_HOME` cada `save` y cada lectura
    // de senal por su cuenta, o sea tres derivaciones de la misma variable
    // global que nadie podia fijar sin afectar a todo el proceso.
    let state = store::StateDir::from_env();

    // La carga va despues de las comprobaciones locales (baratas) y ANTES de
    // tomar la terminal: un fallo de configuracion o de credenciales tiene que
    // salir por stderr con la pantalla aun normal. Resuelto tras el alternate
    // screen, el usuario veria una pantalla en negro y el mensaje se perderia
    // al salir.
    // The API config travels alongside the source: only `--jira` mode reads
    // `config.toml`, so only there can `[api].port` exist. Plain `ckan` touches
    // neither the config nor starts any thread.
    let (source, api) = if want_jira {
        let (jira, api) = load_jira_or_exit(&state);
        (Some(jira), api)
    } else {
        (None, None)
    };

    // The API port is bound HERE, on the main thread, BEFORE taking the
    // terminal. A busy port must fail loudly: a zombie ckan left holding the
    // port would otherwise keep serving stale data while this one starts its TUI
    // anyway, and a coordinator hitting the port would read garbage without
    // knowing. So on a bind failure we abort with a message on the still-normal
    // screen and a non-zero exit, and only a listener that IS ours is handed to
    // the TUI. Done before enable_raw_mode on purpose: the alternate screen would
    // swallow the message. `None` when there is no `[api]` section: no bind, no
    // change from before. The running cap travels with the bound listener, so
    // the one place that starts the API also hands `App` the cap it enforces.
    let listener = api.map(|api| (bind_api_or_exit(api.port), api.running_cap));

    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    let mut term = Terminal::new(CrosstermBackend::new(out))?;

    let res = run(&mut term, state, source, listener);

    disable_raw_mode()?;
    execute!(
        term.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    term.show_cursor()?;
    res
}

/// Monta la vista de Jira para el arranque, o aborta con un mensaje que diga
/// que hacer.
///
/// Se sale por stderr y no se abre la TUI: sin configuracion o sin credenciales
/// no hay tablero que pintar, y una pantalla en blanco dentro del alternate
/// screen esconderia el motivo.
fn load_jira_or_exit(state: &store::StateDir) -> (Jira, Option<config::ApiConfig>) {
    match load_jira(state) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("ckan: {}", e);
            eprintln!("Run ckan --jira-check for a detailed diagnostic.");
            std::process::exit(1);
        }
    }
}

/// Binds the control API port on the main thread, or aborts ckan with an
/// actionable message and a non-zero exit.
///
/// Called BEFORE the terminal is taken, so the message lands on the normal
/// screen instead of being swallowed by the alternate screen. Aborting (and not
/// degrading to API-off or auto-picking another port) is the least-surprise
/// choice: the coordinator targets a FIXED port, and a second ckan that could
/// not bind must not start while a zombie keeps serving the port with stale data.
///
/// `AddrInUse` gets the "another ckan may be running" wording because that is by
/// far the likeliest cause and it tells the person what to do; any OTHER error
/// (a permission problem, say) shows the real error instead, so a person is not
/// sent chasing a phantom second ckan.
///
/// The returned handle is `api::BoundApi`, opaque on purpose: `main` never names
/// the raw socket type, keeping the socket frontier inside `api.rs` (a probe in
/// `orchestrator.rs` asserts no module but `api.rs`/`jira.rs` names it).
fn bind_api_or_exit(port: u16) -> api::BoundApi {
    match api::bind(port) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("{}", bind_abort_message(port, &e));
            std::process::exit(1);
        }
    }
}

/// Picks the abort line for a failed API bind, given the port and the error.
///
/// Split out from `bind_api_or_exit` so the branch (the AddrInUse wording vs. the
/// real error) is unit-testable WITHOUT binding a real socket: the committee
/// dropped the socket-binding discriminant test as flaky, and this covers the
/// same decision from a plain `io::Error`.
///
/// `AddrInUse` is by far the likeliest failure (a zombie ckan still holding the
/// port), so it gets the actionable "another ckan may be running" wording. Any
/// OTHER error (a permission problem, say) shows the real error instead, so a
/// person is not sent chasing a phantom second ckan.
fn bind_abort_message(port: u16, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::AddrInUse {
        format!(
            "ckan: API port {} already in use; another ckan may be running. Close it or change [api].port.",
            port
        )
    } else {
        format!("ckan: cannot bind the API port {}: {}", port, e)
    }
}

/// Lee la configuracion, autentica y trae las stories.
///
/// El cliente y el mapeo proyecto -> repo se conservan junto al tablero: el
/// arranque de una story los necesita, y volver a leer la configuracion en cada
/// pulsacion seria releer disco para un dato que ya tenemos.
///
/// El error que devuelve es el que impide montar el tablero ENTERO (no hay
/// config, las credenciales no valen, no hay ningun mapeo). El fallo de UN
/// proyecto no llega aqui: se queda dentro de su swimlane, para que un proyecto
/// roto no borre a los demas.
fn load_jira(state: &store::StateDir) -> Result<(Jira, Option<config::ApiConfig>), String> {
    let cfg = config::load().map_err(|e| e.to_string())?;
    if cfg.mappings.is_empty() {
        return Err(format!(
            "{} has no [[mapping]] blocks. Add one per project with jira_project and repo.",
            cfg.path.display()
        ));
    }
    // The API is taken out BEFORE moving `cfg.mappings` into the `Jira`. It
    // travels apart from the board because it is not a board datum: it decides
    // whether `run` opens the API thread, and that is done once at startup.
    let api = cfg.api.clone();

    let client = jira::JiraClient::new(&cfg.jira);
    // Autenticar primero y abortar si falla. No es ceremonial: una busqueda con
    // token invalido devuelve 200 y cero issues (ver MYSELF_PATH en jira.rs), y
    // sin esto el tablero se pintaria vacio como si no hubiera trabajo.
    client.verify_credentials().map_err(|e| e.to_string())?;

    let mut maps = app::ProjectMaps::default();
    let board = load_board(&client, &cfg.mappings, &mut maps);

    // El registro se limpia contra los panes VIVOS al cargar: una asignacion a
    // un pane que el usuario cerro apuntaria a una sesion que ya no existe.
    //
    // Vivos = TODOS los panes (`list_pane_ids`), no solo los que `list_claude_panes`
    // reconoce por la marca del titulo. Un pane recien abierto (o uno parado en
    // un prompt de Claude) no tiene marca todavia y la lista filtrada lo daria
    // por muerto, borrando una asignacion perfectamente valida.
    //
    // El `Option` viaja entero hasta `load`, sin aplanarlo aqui: si tmux no
    // contesta, arrancar el tablero NO puede empezar por borrar el registro.
    let live = tmux::list_pane_ids();
    // El aviso de `gh` va AQUI dentro y no en `main`, detras de la carga: si la
    // configuracion o las credenciales fallan, el tablero no llega a abrirse y
    // avisar de `gh` antes seria hablar de un paso al que no se va a llegar.
    // Detras de la carga, en cambio, ya es seguro que el usuario se pone a
    // trabajar.
    let gh = github::Gh::new();
    warn_if_gh_unusable(&gh);
    Ok((
        Jira {
            board,
            client,
            repos: maps.repos,
            prod_urls: maps.prod_urls,
            mappings: cfg.mappings,
            assignments: store::Assignments::load(state, live.as_deref()),
            gh,
        },
        api,
    ))
}

/// Avisa AL ARRANCAR si `gh` no va a poder publicar, y sigue.
///
/// Al arrancar y no al publicar, que es lo que el usuario pidio: enterarse antes
/// de ponerse a trabajar, no cuando ya ha terminado la story y lo unico que
/// queda es el paso que no se puede dar.
///
/// AVISA Y SIGUE, no aborta. Todo lo demas del tablero —mirar las stories,
/// arrancarlas, conducir sesiones, bloquearlas— funciona sin `gh`; cerrarle el
/// tablero al usuario por una herramienta que solo hace falta en el ultimo paso
/// seria cobrarle el fallo entero por adelantado. Lo que no puede pasar es que
/// se entere al final, y de eso se encarga este aviso.
///
/// Va por stderr y ANTES del alternate screen, igual que los errores de
/// configuracion: dentro de la TUI el mensaje se perderia al salir.
fn warn_if_gh_unusable(gh: &github::Gh) {
    if let Err(e) = gh.check_auth() {
        eprintln!("ckan: {}", e);
        eprintln!(
            "The board opens anyway: this only stops ckan from opening the pull request when a session signals it is done."
        );
    }
}

/// Trae las stories de cada proyecto mapeado y las agrupa en swimlanes.
///
/// Rellena de paso `repos` con la clave REAL del proyecto (`RM`), que es la que
/// tienen las swimlanes y por la que el arranque busca el repo. La del fichero
/// puede ser un nombre (`revolucionmusic`), asi que indexar por ella no valdria.
fn load_board(
    client: &jira::JiraClient,
    mappings: &[config::Mapping],
    maps: &mut app::ProjectMaps,
) -> JiraBoard {
    let mut lanes = Vec::with_capacity(mappings.len());
    for m in mappings {
        // La clave real puede no ser lo que hay en el fichero: el usuario mapea
        // nombres (`revolucionmusic`) y Jira los resuelve a su clave (`RM`).
        let key = match client.resolve_project(&m.jira_project) {
            Ok(p) => p.key,
            Err(e) => {
                lanes.push(ProjectLane::failed(
                    m.jira_project.clone(),
                    m.jira_project.clone(),
                    e.to_string(),
                ));
                continue;
            }
        };
        maps.repos
            .insert(key.clone(), std::path::PathBuf::from(&m.repo));
        // Y LA URL DE PRODUCCION, SOLO SI CONSTA. Un proyecto sin ella no entra en
        // el mapa: la ausencia se DICE cuando se redacta el prompt, y meter aqui
        // una cadena vacia la convertiria en un valor que parece una url.
        if let Some(u) = &m.prod_url {
            maps.prod_urls.insert(key.clone(), u.clone());
        }
        match client.list_stories(&m.jira_project) {
            Ok(stories) => lanes.push(ProjectLane::new(key, m.jira_project.clone(), stories)),
            Err(e) => lanes.push(ProjectLane::failed(
                key,
                m.jira_project.clone(),
                e.to_string(),
            )),
        }
    }
    JiraBoard { lanes }
}

/// Uso breve. Va a stdout porque `--help` pedido a proposito es la salida que
/// el usuario quiere, no un error, y asi se puede pasar por `less`.
fn print_usage() {
    println!("ckan {}", env!("CARGO_PKG_VERSION"));
    println!("A terminal kanban board for the Claude Code sessions in your tmux panes.");
    println!();
    println!("Usage:");
    println!("  ckan                          open the board (must run inside tmux)");
    println!("  ckan --jira                   open the Jira board: one swimlane per project, [s] starts a story");
    println!("  ckan --jira-check [PROJECT]   check the Jira config, credentials and mappings");
    println!("  ckan --help, -h               show this help");
    println!("  ckan --version, -V            show the version");
    println!();
    println!("Example:");
    println!("  ckan --jira-check RM");
    println!();
    println!("Jira settings live in {}", config::config_path().display());
}

fn run<B: Backend>(
    term: &mut Terminal<B>,
    state: store::StateDir,
    jira: Option<Jira>,
    listener: Option<(api::BoundApi, usize)>,
) -> io::Result<()> {
    let mut app = match jira {
        Some(j) => App::new_jira(state, j),
        None => App::new(state),
    };
    // The API runs ONLY if `[api].port` was configured, in which case `main`
    // already bound the port on the main thread and handed the listener down
    // here. With no `[api]`, `listener` is `None`, no thread is opened and the
    // port stays free: that is what keeps `ckan` and `ckan --jira` without
    // `[api]` identical to before. A busy port never reaches this point: `main`
    // aborted before the TUI.
    if let Some((listener, running_cap)) = listener {
        start_api(&mut app, listener, running_cap);
    }
    let mut last = Instant::now();

    loop {
        // Antes de dibujar, fijamos las sub-columnas por seccion segun el ancho
        // actual: la navegacion ←→ lo consulta para moverse entre sub-columnas
        // antes de saltar de seccion.
        if let Ok(sz) = term.size() {
            app.section_cols = ui::section_cols_for_terminal(sz.width);
            // Y cuantas lineas de la ayuda caben, por lo mismo: el cuadro es un
            // porcentaje del area, asi que el numero depende del terminal de
            // AHORA. Lo consulta el scroll para saber donde para.
            app.help_viewport = ui::help_viewport_for_terminal(sz.height, sz.width);
        }
        term.draw(|f| ui::draw(f, &app))?;

        if event::poll(TICK)? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    on_key(&mut app, k);
                }
            }
        }

        // La recarga bloquea el bucle mientras Jira responde (hasta decenas de
        // segundos si no contesta), que es el precio acordado de no meter
        // concurrencia en un bucle de eventos sincrono. Lo que NO se acepta es
        // que la interfaz se quede congelada sin explicacion: dibujamos aqui,
        // despues de que la tecla haya puesto el aviso y ANTES de llamar, para
        // que el "loading from Jira…" este en pantalla durante toda la espera.
        // El `draw` de arriba del bucle no sirve: es anterior a leer la tecla.
        if app.jira_reload_pending {
            app.jira_reload_pending = false;
            term.draw(|f| ui::draw(f, &app))?;
            // El fallo de un proyecto no llega hasta aqui: se queda dentro de su
            // swimlane, para que uno roto no borre a los demas. Por eso la
            // recarga ya no puede fallar entera — lo unico que podia, la
            // configuracion, se leyo y valido al arrancar.
            let loaded = match &app.source {
                app::Source::Jira(j) => {
                    let mut maps = app::ProjectMaps::default();
                    let b = load_board(&j.client, &j.mappings, &mut maps);
                    Some((b, maps))
                }
                app::Source::Tmux => None,
            };
            if let Some((b, maps)) = loaded {
                let n = b.lanes.len();
                app.set_jira_board(b, maps);
                app.status = format!("reloaded · {}", ui::projects(n));
            }
            last = Instant::now();
        }

        // El arranque bloquea por lo mismo que la recarga: la red. Bajar los
        // adjuntos y mover la tarjeta son dos idas a Jira, y el worktree ademas
        // pasa por git. Ya no se espera a que Claude arranque — el contexto va
        // en su `argv` —, pero eso solo quita una parte de la espera, no toda.
        // Se dibuja aqui, con el "starting …" que puso la tecla ya en el estado
        // y ANTES de ejecutar, para que la espera tenga aviso en pantalla en vez
        // de parecer que la interfaz se colgo.
        if let Some(s) = app.start_pending.take() {
            term.draw(|f| ui::draw(f, &app))?;
            app.run_start(s);
            last = Instant::now();
        }

        // El merge bloquea por lo mismo que los dos de arriba —dos invocaciones de
        // `gh` por red y hasta tres peticiones a Jira— y con mas motivo para
        // pintar antes: es la operacion que no se deshace, asi que el usuario
        // acaba de aceptar algo y necesita ver que esta ocurriendo. Se dibuja aqui,
        // con el `merging …` que puso la confirmacion ya en el estado y ANTES de
        // ejecutar.
        if let Some(m) = app.merge_pending.take() {
            term.draw(|f| ui::draw(f, &app))?;
            app.run_merge(m);
            last = Instant::now();
        }

        // Mismo patron que el merge: se pinta el `publishing …` ya puesto y se
        // ejecuta el push + PR, que bloquea por red.
        if let Some(p) = app.publish_pending.take() {
            term.draw(|f| ui::draw(f, &app))?;
            app.run_publish(p);
            last = Instant::now();
        }

        // Drain the control API's command queue and execute what it holds, next
        // to the refresh and by the same rule as `start_pending` above: a start
        // blocks the loop for seconds (worktree + pane + session over the
        // network and git), so the notice is drawn first and the queue is drained
        // after. Draining here and not in `refresh` keeps a POST acted on within
        // one loop instead of waiting up to the 2 s refresh. If it started
        // anything, refresh right away so the snapshot the API serves reflects
        // the new pane on the next poll. The notice is generic because the queue
        // can hold a `Reload` too (POST /refresh): that one only sets
        // `jira_reload_pending`, and the reload block above runs the actual
        // re-read on the next loop iteration, overwriting the status then.
        if app.has_api_commands() {
            app.status = "control API: working…".into();
            term.draw(|f| ui::draw(f, &app))?;
            if app.drain_api_commands() > 0 {
                app.refresh();
            }
            last = Instant::now();
        }

        if last.elapsed() >= REFRESH {
            app.refresh();
            last = Instant::now();
        }

        // El polling de los reviews va APARTE del refresco y con su propio
        // periodo, que se mira dentro de `poll_reviews`: cada ciclo lanza un
        // proceso `gh` por story publicada, y meterlo en los 2 s del tablero
        // serian N procesos cada dos segundos. Ver `app::REVIEW_POLL`.
        //
        // Se llama en cada vuelta y no cada `REFRESH` a proposito: quien decide
        // si toca es el reloj de `App`, que es donde vive el estado que lo
        // implementa. Colgarlo del `if` de arriba ataria los dos periodos.
        //
        // SE DIBUJA ANTES DE BLOQUEAR, igual que la recarga y el arranque de
        // arriba, y aqui CON MAS MOTIVO: aquellas las pidio el usuario con una
        // tecla y esta ocurre sola. Un `gh` lento congela el bucle de eventos —ni
        // `q` responde— y sin este aviso la interfaz parecia colgada sin decir por
        // que. El texto lo pone `App::poll_pending`, que es quien sabe si hay algo
        // que pollear; si no lo hay, no se dibuja de mas.
        if let Some(msg) = app.poll_pending() {
            app.status = msg;
            term.draw(|f| ui::draw(f, &app))?;
        }
        app.poll_reviews();

        if app.should_quit {
            app.persist();
            return Ok(());
        }
    }
}

/// Starts the API thread over the already-bound listener and attaches the
/// snapshot mailbox to it.
///
/// The HTTP stays in `api.rs`, which is where it cannot leave; here we only
/// create the shared mailbox and hand it to `App` so it rewrites it on every
/// refresh. The port was already bound by `main` on the main thread before the
/// TUI, so there is no bind (and no failure) left to handle: a busy port aborted
/// ckan before we ever got here. This side only spawns the accept loop.
///
/// `running_cap` is `[api] running_cap` (3 by default). It goes to `App`, which
/// enforces it against live state and publishes it in every snapshot as `cap`,
/// which is how the API thread gets the same number for its early `409`.
fn start_api(app: &mut App, listener: api::BoundApi, running_cap: usize) {
    use std::sync::{Arc, Mutex};
    // The cap goes in BEFORE the first snapshot is built: that snapshot is what
    // the API thread serves until `attach_api` republishes, and its `cap` is
    // what `POST /start` checks. Built with the default it would report 3 and
    // answer spurious 409s for a configured cap above 3.
    app.set_api_running_cap(running_cap);
    // First snapshot already built, so an API call before the first refresh does
    // not see an empty board.
    let snapshot = Arc::new(Mutex::new(app.build_api_snapshot()));
    // The reverse queue: the API thread pushes write commands (`Start`) onto it,
    // the TUI drains it in its loop.
    let commands: api::CommandQueue = Arc::new(Mutex::new(Vec::new()));
    // The Claude projects root the transcript reader walks. Resolved once here,
    // from `$HOME`, and handed to the API thread as a parameter so the reader
    // never touches the environment itself (a test points it at a temp dir).
    let projects_root = transcript::claude_projects_root();
    api::serve(listener, Arc::clone(&snapshot), Arc::clone(&commands), projects_root);
    app.attach_api(snapshot, commands);
}

/// EL DESPACHADOR DE TECLAS. Todo lo que el usuario pulsa entra por aqui.
///
/// Es `pub(crate)` y no privada SOLO por las pruebas, y la razon es la que costo
/// esta ronda: `app::tests::press_m` llamaba a `app.confirm_merge()` a mano, o sea
/// que media un camino que el usuario NO recorre y dejaba el mapeo de teclas SIN
/// ATAR. Con `m` como tecla de confirmacion, `mm` de una tecleada mergeaba sin
/// pintar un frame y la suite entera seguia en verde — y cambiar la tecla a `y`
/// tambien la dejaba en verde, que es la otra mitad del mismo agujero.
///
/// Un test que llama al metodo no ata el despachador. Por eso las pruebas del
/// merge entran POR AQUI, con `KeyEvent`s de verdad.
pub(crate) fn on_key(app: &mut App, k: KeyEvent) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);

    // Tomamos el modo por valor para poder mutar `app` dentro de cada rama.
    let mode = std::mem::replace(&mut app.mode, Mode::Board);

    match mode {
        Mode::Board => {
            app.mode = Mode::Board;
            on_board_key(app, k, ctrl);
        }

        Mode::PromptEdit {
            idx,
            mut buf,
            mut cur,
        } => match k.code {
            KeyCode::Esc => app.mode = Mode::Board,
            KeyCode::Char('s') if ctrl => app.commit_prompt(idx, buf),
            KeyCode::Enter => {
                buf.insert(cur, '\n');
                cur += 1;
                app.mode = Mode::PromptEdit { idx, buf, cur };
            }
            KeyCode::Backspace => {
                if cur > 0 {
                    // Retrocedemos hasta el limite de caracter anterior para no
                    // partir un multibyte por la mitad.
                    let mut p = cur - 1;
                    while p > 0 && !buf.is_char_boundary(p) {
                        p -= 1;
                    }
                    buf.remove(p);
                    cur = p;
                }
                app.mode = Mode::PromptEdit { idx, buf, cur };
            }
            KeyCode::Char(c) => {
                buf.insert(cur, c);
                cur += c.len_utf8();
                app.mode = Mode::PromptEdit { idx, buf, cur };
            }
            _ => app.mode = Mode::PromptEdit { idx, buf, cur },
        },

        Mode::NoteEdit {
            pane,
            mut doing,
            mut next,
            mut field,
        } => {
            let done = match k.code {
                KeyCode::Esc => {
                    app.mode = Mode::Board;
                    true
                }
                KeyCode::Char('s') if ctrl => {
                    app.commit_note(pane.clone(), doing.clone(), next.clone());
                    true
                }
                KeyCode::Enter => {
                    app.commit_note(pane.clone(), doing.clone(), next.clone());
                    true
                }
                KeyCode::Tab | KeyCode::Down | KeyCode::Up => {
                    field = 1 - field;
                    false
                }
                KeyCode::Backspace => {
                    let b = if field == 0 { &mut doing } else { &mut next };
                    b.pop();
                    false
                }
                KeyCode::Char(c) => {
                    let b = if field == 0 { &mut doing } else { &mut next };
                    b.push(c);
                    false
                }
                _ => false,
            };
            if !done {
                app.mode = Mode::NoteEdit {
                    pane,
                    doing,
                    next,
                    field,
                };
            }
        }

        Mode::LaneRename { lane, mut buf } => match k.code {
            KeyCode::Esc => app.mode = Mode::Board,
            KeyCode::Enter => app.commit_rename(lane, buf),
            KeyCode::Backspace => {
                buf.pop();
                app.mode = Mode::LaneRename { lane, buf };
            }
            KeyCode::Char(c) => {
                buf.push(c);
                app.mode = Mode::LaneRename { lane, buf };
            }
            _ => app.mode = Mode::LaneRename { lane, buf },
        },

        Mode::SendConfirm {
            prompt_idx,
            targets,
            mut sel,
        } => match k.code {
            KeyCode::Esc => {
                app.mode = Mode::Board;
                app.status = "send cancelled".into();
            }
            KeyCode::Up => {
                sel = sel.saturating_sub(1);
                app.mode = Mode::SendConfirm {
                    prompt_idx,
                    targets,
                    sel,
                };
            }
            KeyCode::Down => {
                sel = (sel + 1).min(targets.len().saturating_sub(1));
                app.mode = Mode::SendConfirm {
                    prompt_idx,
                    targets,
                    sel,
                };
            }
            KeyCode::Enter => {
                if let Some((id, _)) = targets.get(sel) {
                    app.do_send(prompt_idx, id.clone());
                } else {
                    app.mode = Mode::Board;
                }
            }
            _ => {
                app.mode = Mode::SendConfirm {
                    prompt_idx,
                    targets,
                    sel,
                }
            }
        },

        // Por defecto NO: solo `y` arranca. Cualquier otra tecla cancela, que es
        // lo que ya hace el `[y/N]` del script `wt` del usuario. Esto crea
        // directorios y mueve tarjetas en Jira: aceptarlo por accidente con un
        // Enter de mas seria el fallo caro.
        Mode::StartConfirm(s) => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_start(s),
            _ => {
                app.mode = Mode::Board;
                app.status = "start cancelled — nothing was created".into();
            }
        },

        // Por defecto NO, igual que el arranque, y con MAS motivo: esto mergea un
        // Pull Request, que es la unica cosa que ckan hace y no se puede deshacer.
        //
        // CONFIRMA `y`, Y NO LA `m` QUE ABRIO EL CUADRO. Antes confirmaba `m` y el
        // argumento era que repetirla es "un gesto de esta operacion"; era el
        // razonamiento al reves. La inercia peligrosa no es venir de otro cuadro:
        // es REPETIR LA TECLA QUE ACABAS DE PULSAR, que es lo que cualquiera hace
        // cuando una tecla no parece haber respondido —y lo que hace el autorepeat
        // del teclado solo—. MEDIDO por este mismo despachador antes del cambio:
        // `mm` daba 1 merge sin pintar un frame, y `jmm` bajaba el cursor y
        // mergeaba la story de abajo. Una confirmacion que se acepta con la misma
        // tecla que la abre no confirma nada.
        //
        // `y` es ademas la tecla que YA significa "si" en este producto
        // (`StartConfirm`), y rompe la cadena de repeticion. El cuadro la nombra.
        Mode::MergeConfirm(m) => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_merge(m),
            _ => {
                app.mode = Mode::Board;
                app.status = "merge cancelled — nothing was merged".into();
            }
        },

        Mode::PublishConfirm(p) => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_publish(p),
            _ => {
                app.mode = Mode::Board;
                app.status = "publish cancelled — nothing was pushed".into();
            }
        },

        // La ayuda HACE SCROLL, y sus teclas son `j`/`k`: las MISMAS que mueven
        // el cursor en el tablero, asi que no hay nada nuevo que aprender. No se
        // añaden mas de las necesarias — ni `g`/`G`, ni PageUp/PageDown— porque el
        // texto que hay que alcanzar se alcanza con estas dos y cada tecla de mas
        // es una que puede colisionar con la siguiente que haga falta.
        //
        // Las flechas van con ellas por la misma razon que en el tablero: quien
        // llega sin saber las de vi prueba las flechas primero.
        Mode::Help => {
            match k.code {
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') => app.mode = Mode::Board,
                KeyCode::Char('j') | KeyCode::Down => {
                    app.scroll_help(1);
                    app.mode = Mode::Help;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    app.scroll_help(-1);
                    app.mode = Mode::Help;
                }
                _ => app.mode = Mode::Help,
            }
        }

        // Por defecto NO, igual que el arranque y el merge: esto BORRA UN
        // DIRECTORIO DEL DISCO DEL USUARIO, que no se deshace.
        //
        // Confirma `y`, la misma que los otros dos cuadros, y NO la `w` que lo
        // abrio: repetir la tecla que acabas de pulsar es lo que hace cualquiera
        // cuando no parece haber respondido —y lo que hace el autorepeat solo—.
        // Es la leccion que el cuadro del merge ya pago; aqui se aplica de
        // entrada.
        Mode::CleanupConfirm(c) => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_cleanup(c),
            _ => {
                app.mode = Mode::Board;
                app.status = "cleanup cancelled — nothing was removed".into();
            }
        },

        // Por defecto NO, igual que los otros tres cuadros. Lo que se acepta aqui
        // NO es irreversible —se escribe un fichero y se abre un pane— pero lo que
        // deja delante del usuario es un despliegue listo para lanzar sobre un
        // Jenkins COMPARTIDO, y esa puerta no se abre por un Enter de mas.
        //
        // Confirma `y`, la misma que los otros tres, y NO la `p` que lo abrio:
        // repetir la tecla que acabas de pulsar es lo que hace cualquiera cuando no
        // parece haber respondido —y lo que hace el autorepeat solo—. Es la leccion
        // que el cuadro del merge ya pago.
        //
        // El mensaje dice "nothing was prepared" y no "nothing was deployed":
        // afirmar lo segundo sugeriria que aceptar SI despliega, que es exactamente
        // lo que esta tecla no hace.
        Mode::PrepareConfirm(p) => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_prepare(p),
            _ => {
                app.mode = Mode::Board;
                app.status = "prepare cancelled — nothing was prepared".into();
            }
        },

        // Por defecto NO, igual que los otros cuatro cuadros. Lo que se acepta aqui
        // es todavia MENOS que en el de `p` —se escribe un fichero y se abre un
        // pane que va a MIRAR— y aun asi se pregunta: abrir panes solos llena la
        // pantalla del usuario, y es el quien decide cuando se mira produccion.
        //
        // Confirma `y`, la misma que los otros cuatro, y NO la `v` que lo abrio:
        // repetir la tecla que acabas de pulsar es lo que hace cualquiera cuando no
        // parece haber respondido. Es la leccion que el cuadro del merge ya pago.
        //
        // El mensaje dice "nothing was checked" y no "nothing was read": lo segundo
        // sugeriria que aceptar hace que CKAN lea produccion, que es exactamente lo
        // que esta tecla no hace ni al confirmar.
        Mode::ProdCheckConfirm(c) => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_prod_check(c),
            _ => {
                app.mode = Mode::Board;
                app.status = "check cancelled — nothing was checked".into();
            }
        },
    }
}

fn on_board_key(app: &mut App, k: KeyEvent, ctrl: bool) {
    // El tablero de Jira tiene su propio juego de teclas: no se atan las que
    // crean prompts, editan notas o mueven lanes, porque ahi las tarjetas son
    // stories y el indice de la seleccion apunta a otra lista.
    if app.is_read_only() {
        on_jira_board_key(app, k);
        return;
    }
    on_tmux_board_key(app, k, ctrl);
}

/// Teclas del tablero de Jira: navegar, arrancar una story, recargar, ayuda y
/// salir.
fn on_jira_board_key(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::Char('?') => app.open_help(),
        KeyCode::Left | KeyCode::Char('h') => app.move_col(-1),
        KeyCode::Right | KeyCode::Char('l') => app.move_col(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_row(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_row(1),
        // Solo se pide: la carga la sirve el bucle, despues de pintar el aviso.
        KeyCode::Char('r') => app.request_jira_reload(),
        // `s` de start, y NO Enter: Enter ya salta a un pane en el tablero de
        // tmux, y la misma tecla para "saltar a un pane" y para "crear
        // directorios y mover tarjetas en Jira" es como se dispara algo sin
        // querer. Aqui solo se PREPARA: nada se crea hasta confirmar.
        KeyCode::Char('s') => app.start_selected(),
        // Enter SALTA AL PANE, exactamente igual que en el tablero de tmux. Esta
        // es la otra mitad de la decision de arriba: `s` no es Enter PORQUE Enter
        // ya significa "llevame a la sesion", y ese significado tiene que valer en
        // los dos tableros o la tecla miente en uno de ellos. Faltaba, sin mas.
        KeyCode::Enter => app.focus_story_pane(),
        // `c` de continuous, la MISMA tecla que en el tablero de tmux y con el
        // mismo significado. NO se reutiliza `s`: `s` arranca la story, y juntar
        // "arrancar" con "empezar a teclear en tu sesion" en una tecla es como se
        // dispara sin querer lo segundo queriendo lo primero.
        //
        // Sin confirmacion, al reves que `s`: activar continuous no crea nada, no
        // toca Jira y se apaga con la misma tecla. La confirmacion se guarda para
        // lo irreversible.
        KeyCode::Char('c') => app.toggle_continuous(),
        // `m` de merge, y la tecla ESTABA LIBRE: las ocupadas son
        // `? J K R Y c d e h j k l n q r s y`. Minuscula porque las minusculas
        // actuan sobre la story seleccionada, que es la convencion de este
        // tablero.
        //
        // CON CONFIRMACION, como `s` y al reves que `c`: esto MERGEA UN PULL
        // REQUEST, que es lo unico que ckan hace y no se deshace. Aqui solo se
        // PREPARA; nada se mergea hasta confirmar.
        KeyCode::Char('m') => app.merge_selected(),
        // `w` de worktree, y ESTABA LIBRE: las ocupadas son
        // `? J K R Y c d e h j k l m n q r s y`. `x` se descarto en revision: seria
        // la unica tecla destructiva del producto y esta pegada a `s`, `d` y `c`,
        // que son de uso frecuente. `w` esta lejos de todas ellas, es la inicial de
        // lo que borra, y es minuscula como el resto de acciones sobre la story
        // seleccionada.
        //
        // CON CONFIRMACION, y ademas con una NEGATIVA que la confirmacion no puede
        // levantar: si hay trabajo sin commitear dentro, no se borra aunque el
        // usuario diga que si. Aqui solo se PREPARA; nada se borra hasta confirmar.
        // `d` de DEPLOY (preparar el despliegue). Antes era `p`, que se libero para
        // `publish`: publicar una story lista es la accion frecuente del ciclo y se
        // gano la inicial. `d` es libre en el tablero de Jira —solo borra prompt en
        // el de tmux, otro despachador— y ahora dice lo que la tecla prepara: el
        // deploy. Sigue lejos de `w`, la unica destructiva.
        //
        // CON CONFIRMACION, como `s`, `m` y `w`: no porque sea irreversible —no lo
        // es— sino porque lo que deja abierto es un despliegue listo para lanzar
        // sobre un Jenkins compartido. Aqui solo se PREPARA; nada se escribe ni se
        // abre hasta confirmar, y NADA se despliega ni siquiera despues.
        KeyCode::Char('d') => app.prepare_selected(),
        // `p` de PUBLISH: empuja la rama y abre el Pull Request de una story que
        // termino. Se libero de `prepare` (ahora `d`) porque publicar es la accion
        // frecuente del ciclo y se gano la inicial. Existe para no depender de que
        // la sesion escriba el `done`: a veces termina y no lo hace, y la story se
        // quedaba sin PR. Comprueba el estado al pulsar y CON CONFIRMACION, como el
        // merge: abre un PR hacia fuera.
        KeyCode::Char('p') => app.publish_selected(),
        // `v` de VERIFY, y ESTABA LIBRE: las ocupadas son
        // `? J K R Y c d e h j k l m n p q r s w y`. NO es `t` de *test*: lo que
        // esta tecla hace no es testear, y *un nombre que miente es el defecto que
        // `p` vino a evitar*. `v` es la inicial de lo que hace, esta lejos de `w`
        // —la unica destructiva— y de `p`, y es minuscula como el resto de acciones
        // sobre la story seleccionada.
        //
        // CON CONFIRMACION, como `s`, `m`, `w` y `p`: no porque sea irreversible
        // —leer no lo es— sino porque abrir panes solos llena la pantalla del
        // usuario, y es el quien decide cuando se mira produccion.
        //
        // Y CKAN NO ABRE NINGUNA CONEXION A PRODUCCION, ni al confirmar: escribe un
        // fichero, pide un pane y comenta el hito en Jira. Quien mira es la sesion
        // que queda abierta, en solo lectura.
        KeyCode::Char('v') => app.prod_check_selected(),
        KeyCode::Char('w') => app.cleanup_selected(),
        _ => {}
    }
}

fn on_tmux_board_key(app: &mut App, k: KeyEvent, _ctrl: bool) {
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    match k.code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::Char('?') => app.open_help(),
        // Shift+J/K mueven la lane entera; van antes que las minusculas.
        KeyCode::Char('J') => app.move_lane(true),
        KeyCode::Char('K') => app.move_lane(false),
        KeyCode::Down if shift => app.move_lane(true),
        KeyCode::Up if shift => app.move_lane(false),
        KeyCode::Left | KeyCode::Char('h') => app.move_col(-1),
        KeyCode::Right | KeyCode::Char('l') => app.move_col(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_row(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_row(1),
        KeyCode::Char(c @ '1'..='9') => {
            let lane = c.to_digit(10).unwrap() as usize - 1;
            app.assign_lane(lane);
        }
        KeyCode::Char('n') => app.start_new_prompt(),
        KeyCode::Char('e') => app.start_edit(),
        KeyCode::Char('d') => app.delete_selected(),
        KeyCode::Char('y') => app.copy_selected(),
        KeyCode::Char('s') => app.start_send(),
        KeyCode::Char('c') => app.toggle_continuous(),
        KeyCode::Char('R') => app.start_rename(),
        KeyCode::Char('r') => {
            app.refresh();
            app.status = "refreshed".into();
        }
        KeyCode::Enter => app.focus_selected(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr_in_use_gets_the_actionable_another_ckan_message() {
        // The likeliest cause of a bind failure is a second ckan already holding
        // the port, so this branch names it and says what to do. Built from a
        // plain io::Error, no socket bound (the socket-binding discriminant test
        // was dropped as flaky; this covers the same decision).
        let e = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        let msg = bind_abort_message(1989, &e);
        assert!(msg.contains("1989"), "names the port: {}", msg);
        assert!(msg.contains("already in use"), "says busy: {}", msg);
        assert!(msg.contains("another ckan"), "names the likely cause: {}", msg);
        assert!(msg.contains("[api].port"), "says how to fix it: {}", msg);
    }

    #[test]
    fn other_bind_errors_show_the_real_error_not_the_another_ckan_text() {
        // A non-AddrInUse failure (a permission problem, say) must show the real
        // error, so a person is not sent chasing a phantom second ckan.
        let e = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let msg = bind_abort_message(1989, &e);
        assert!(msg.contains("1989"), "names the port: {}", msg);
        assert!(
            !msg.contains("another ckan"),
            "must not blame a second ckan: {}",
            msg
        );
        // It carries the actual error's own text, distinct from the AddrInUse line.
        assert!(
            msg.contains(&e.to_string()),
            "shows the real error: {}",
            msg
        );
    }
}

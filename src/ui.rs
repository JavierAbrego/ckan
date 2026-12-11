//! Dibujado del tablero.

use crate::app::{
    App, Cleanup, Col, Merge, Mode, Prepare, ProdCheck, Publish, Source, Start, StoryPane,
};
use crate::store::{fmt_dur, now, N_LANES};
use crate::tmux::State;
use ratatui::prelude::*;
use ratatui::widgets::*;

const COL_TITLES: [&str; 3] = ["📝 TODO", "⏳ IN PROGRESS", "✅ WAITING"];

// Paleta por funcion, no por color. DarkGray desaparece casi por completo:
// sobre fondos oscuros habituales queda por debajo de un contraste legible.
//
// TEXT     texto principal, maxima legibilidad
// DIM      secundario pero que hay que poder leer (ayuda, titulos de Claude)
// FAINT    verdaderamente accesorio (ubicacion del pane, "no note")
const TEXT: Color = Color::White;
const DIM: Color = Color::Rgb(200, 200, 210);
const FAINT: Color = Color::Rgb(140, 140, 150);
/// Cabecera de columna inactiva: se distingue de la activa sin perderse.
const HEAD_OFF: Color = Color::Rgb(165, 165, 178);

/// Colores por lane, para que el ojo agrupe sin leer.
const LANE_COLORS: [Color; N_LANES] = [
    Color::Cyan,
    Color::Green,
    Color::Magenta,
    Color::Yellow,
    Color::Blue,
    Color::LightRed,
    // Los seis de arriba son la paleta original y no se mueven de posicion:
    // quien ya tenga swimlanes asignadas las sigue viendo del mismo color.
    // Los tres nuevos van en RGB porque la paleta nombrada ya no da tonos que
    // se separen de los anteriores manteniendo contraste sobre fondo oscuro.
    Color::Rgb(255, 140, 40),  // naranja
    Color::Rgb(235, 140, 175), // rosa
    Color::Rgb(190, 150, 255), // lila
];

/// Una nota mas vieja que esto ya no es de fiar: la marcamos.
const STALE_SECS: u64 = 3600;

/// Marca de que hay contenido fuera de pantalla. La usan los DOS scrolls —el de
/// swimlanes (`draw_lanes`) y el interno de columna (`render_cards`)— desde
/// aqui, y no cada uno con su literal, porque comparten vocabulario a proposito:
/// el usuario aprende una sola marca. Si se duplicaran, cambiar una dejaria la
/// otra distinta sin que nada lo impidiera.
const MORE_UP: &str = "▲ more";
const MORE_DOWN: &str = "▼ more";

/// Columnas que ocupa la marca, para los dos scrolls. Supuesto fragil aislado
/// aqui: si el texto cambia, el ancho tiene que cambiar con el, porque de el
/// depende que la marca quepa en la seccion mas estrecha y que no se coma la
/// tarjeta seleccionada. Un test lo comprueba contra `MORE_UP`/`MORE_DOWN` para
/// que no se quede obsoleto.
///
/// Son 6 y no 7 aunque `▲` parezca ancho: es de anchura ambigua en Unicode y
/// ratatui lo mide como UNA columna, que es la medida que manda porque es la
/// que usa al dibujar. Con 7 la marca se quedaba pegada al borde por dentro,
/// con una columna muerta detras (MEDIDO a 80x24: `▼ more │` en vez de
/// `▼ more│`). No truncaba nada —la reserva era un superconjunto del texto—,
/// pero el ancho no era el que decia ser.
const MORE_W: u16 = 6;

// Pista de la tarjeta huerfana (en desarrollo y sin pane), partida en tres
// trozos solo para poder resaltar la tecla. Va aqui, y no incrustada en
// `pane_mark`, porque su longitud es un supuesto fragil: tiene que caber en la
// seccion mas estrecha que dibujamos.
const ORPHAN_MARK: &str = "· no pane";
const ORPHAN_KEY: &str = " · s";
const ORPHAN_TAIL: &str = " restarts";

/// Marca de una sesion viva que aun no ha pintado estado en su titulo. Vive
/// junto a la pista huerfana y por el mismo motivo: es el texto que sale en su
/// lugar, y tiene que caber en la misma seccion estrecha.
///
/// Dice "open" y no "starting" porque eso es TODO lo que se sabe: el pane existe
/// y no tiene marca en el titulo. Arrancar es solo el caso comun; un pane que
/// perdio la marca —o uno donde el usuario salio de Claude a la shell— seguiria
/// aqui indefinidamente, y "starting" estaria mintiendo todo ese rato.
const SILENT_MARK: &str = "· session open";

/// Marca de una story YA PUBLICADA: hay Pull Request abierto.
///
/// Vive aqui con las otras porque su longitud es el mismo supuesto fragil: tiene
/// que caber en la seccion mas estrecha (23 columnas de texto a 80x24), y este
/// texto mide 12 — con `⟳ ` delante son 14, que siguen cabiendo.
///
/// Dice "PR open" y no "published" ni "in review": lo que consta es que el Pull
/// Request se abrio. Que la tarjeta llegara a In Review es otra cosa —puede haber
/// fallado, y el proyecto puede no tener estado de revision— y afirmarlo aqui
/// seria un aviso que miente.
const PUBLISHED_MARK: &str = "⇧ PR open";

/// Marca de una story a la que el revisor ha PEDIDO CAMBIOS.
///
/// MISMA FAMILIA VISUAL que `⚑ needs you` —el mismo simbolo y el mismo amarillo—
/// porque para el usuario es lo mismo: ALGO ESPERA POR TI. Inventar aqui otro
/// distintivo haria que las dos noticias que piden lo mismo se leyeran como
/// cosas distintas. Lo que cambia es la palabra, porque lo que hay que hacer no
/// es lo mismo: alli la sesion pide algo tuyo, aqui hay comentarios que resolver.
///
/// Vive junto a las otras porque su longitud es el mismo supuesto fragil: tiene
/// que caber en la seccion mas estrecha (23 columnas de texto a 80x24). MEDIDO:
/// mide 17 columnas, y con el `⟳ ` de continuous delante 19.
const CHANGES_MARK: &str = "⚑ review changes";

/// Marca de una story APROBADA.
///
/// Familia visual DISTINTA de la de arriba a proposito, y esta vez la diferencia
/// es el mensaje: una aprobacion no espera nada de ti, asi que no puede llevar el
/// `⚑` que significa "algo espera por ti". Comparte simbolo con `PUBLISHED_MARK`
/// —es la misma noticia un paso mas adelante, el Pull Request— y sustituye a
/// aquella cuando llega.
///
/// Dice "approved" y NO "ready to merge": lo que consta es que un revisor aprobo,
/// no que el merge pueda hacerse (puede faltar CI, o otro revisor). Afirmarlo
/// seria un aviso que miente. El merge es T14.
///
/// MEDIDO: 10 columnas, 12 con `⟳ ` delante. Cabe en las 23 de la seccion mas
/// estrecha.
/// Es `pub(crate)` por lo mismo que `MERGED_MARK` y `MERGE_UNCONFIRMED_MARK`: la
/// prueba que comprueba que la duda del merge GANA a esta marca vive en `app.rs`,
/// que es el unico sitio con el montaje capaz de colgar un merge de verdad. Un
/// literal copiado alli seguiria en verde si el texto cambiara aqui.
pub(crate) const APPROVED_MARK: &str = "⇧ approved";

/// Marca de una story cuyo Pull Request YA ESTA MERGEADO.
///
/// FAMILIA `⇧` y NO `⚑`, y es la misma distincion que separa a `⇧ approved` de
/// `⚑ review changes`: el `⚑` significa "algo espera por ti", y un PR mergeado NO
/// PIDE NADA AL USUARIO. Ponerle el `⚑` haria que la unica noticia buena del ciclo
/// se leyera como una tarea pendiente.
///
/// Comparte simbolo con `⇧ PR open` y `⇧ approved` porque es la misma noticia dos
/// pasos mas adelante —el Pull Request— y SUSTITUYE a las dos cuando llega.
///
/// Dice "merged" y nada mas: es lo unico que consta. NO dice "done" ni "shipped",
/// que hablarian de la tarjeta —que puede no haberse movido, si el workflow no
/// ofrece estado terminal— ni de un despliegue que ckan no ha visto.
///
/// MEDIDO: 8 columnas, 10 con el `⟳ ` de continuous delante. Cabe de sobra en las
/// 23 de la seccion mas estrecha, y no cambia el peor caso —que sigue siendo
/// `⚑ polling stopped`, con 17—. Se mide con las otras en
/// `every_review_mark_fits_the_narrowest_section`.
///
/// Es `pub(crate)` y no privada porque la prueba que la mide EN LA PANTALLA vive
/// en `app.rs` —es la unica con el montaje e2e capaz de llevar una story hasta el
/// merge de verdad— y un literal `"⇧ merged"` copiado alli seria un literal
/// copiado: cambiar el texto aqui dejaria aquella prueba en verde buscando una
/// marca que ya no se pinta.
pub(crate) const MERGED_MARK: &str = "⇧ merged";

/// Marca de una story cuyo polling de reviews SE PARO: su worktree ya no existe.
///
/// MISMA FAMILIA VISUAL que `⚑ needs you` y `⚑ review changes` —el `⚑` amarillo—
/// porque significa lo mismo que ellas: ALGO ESPERA POR TI. Aqui lo que espera es
/// arrancar la story otra vez, sin lo cual no vuelve a haber reviews nunca.
///
/// Es el RASTRO DURABLE de un estado permanente, y por eso esta marca existe: la
/// barra se sobrescribe en el siguiente refresco, asi que un aviso que solo
/// viviera alli se veria una vez y se perderia — mientras ckan seguia sin pollear
/// y la tarjeta seguia diciendo `⇧ PR open`, que es lo contrario de lo que pasa.
///
/// Vive junto a las otras porque su longitud es el mismo supuesto fragil: tiene
/// que caber en la seccion mas estrecha (23 columnas de texto a 80x24). MEDIDO:
/// mide 17 columnas, y con el `⟳ ` de continuous delante 19. Es la marca MAS
/// ANCHA de las tres —`⚑ review changes` mide 16 y `⇧ approved` 10—, o sea que
/// el peor caso conocido pasa a ser esta: quedan 4 columnas de margen, y quien
/// anada palabras aqui es quien primero se sale. Las tres se miden juntas en
/// `every_review_mark_fits_the_narrowest_section`, que saca el ancho del
/// `Layout` real y no de un numero cableado.
///
/// NO lleva la tecla dentro: no cabe (`⚑ polling stopped · s` son 21, y con `⟳ `
/// 23 justas, que es el borde exacto de la seccion mas estrecha). La instruccion
/// con la tecla literal va en la barra (`polling_stopped_summary`) y en la ayuda.
const POLLING_STOPPED_MARK: &str = "⚑ polling stopped";

/// Marca de una story cuyo `pr merge` acabo SIN QUE CONSTE si ocurrio.
///
/// FAMILIA `⚑` y no `⇧`, y es la misma distincion que separa `⚑ review changes` de
/// `⇧ approved`: el `⚑` significa "algo espera por ti", y aqui lo que espera es que
/// el usuario VAYA A MIRAR GITHUB. Es la unica de las cinco marcas del Pull Request
/// que pide trabajo y no informa de un desenlace, porque es la unica en la que no
/// hay desenlace que informar.
///
/// # POR QUE ES UNA MARCA Y NO UNA LINEA DE LA BARRA
///
/// Porque este aviso es IRRENUNCIABLE —dice que la operacion irreversible puede
/// haberse hecho— y la barra es efimera por diseno. Y no era una carrera que se
/// pudiera perder de vez en cuando: el ciclo de reviews pisaba el mensaje EN LA
/// MISMA VUELTA del bucle, asi que no se veia NUNCA. MEDIDO muestreando la pantalla
/// cada 0,35 s: `merging PROJECT-1234…` y despues `checking reviews · 1 story…`, sin
/// un solo frame en medio. Ver `store::Store::merge_unconfirmed`.
///
/// Dice "unconfirmed" y no "merge failed" ni "merged": las dos afirmarian un
/// desenlace, y lo que consta es que no consta. Mismo vocabulario que el mensaje de
/// la barra (`MERGE UNCONFIRMED`), que es el mismo hecho contado en el otro sitio.
///
/// NO lleva la tecla dentro, igual que `⚑ polling stopped` y por lo mismo: no cabe,
/// y ademas aqui la instruccion no es una tecla sino ir a GitHub. La lleva la barra.
///
/// MEDIDO: 19 columnas, 21 con el `⟳ ` de continuous delante. Cabe en las 23 de la
/// seccion mas estrecha y PASA A SER EL PEOR CASO conocido —`⚑ polling stopped`
/// media 17—: quedan 2 columnas de margen, y quien anada una palabra aqui es quien
/// primero se sale. Se mide con las demas en
/// `every_review_mark_fits_the_narrowest_section`, que saca el ancho del `Layout`
/// real.
///
/// Es `pub(crate)` por lo mismo que `MERGED_MARK`: la prueba que la mide EN LA
/// PANTALLA vive en `app.rs`, que es el unico sitio con el montaje e2e capaz de
/// llevar una story hasta un merge que se cuelga. Un literal `"⚑ merge unconfirmed"`
/// copiado alli seria un literal copiado: cambiar el texto aqui dejaria aquella
/// prueba en verde buscando una marca que ya no se pinta.
pub(crate) const MERGE_UNCONFIRMED_MARK: &str = "⚑ merge unconfirmed";

/// Marca de una story cuyo despliegue esta PREPARADO y esperando al usuario.
///
/// FAMILIA `⚑` y no `⇧`, como `⚑ needs you` y `⚑ review changes`: el `⚑` significa
/// "algo espera por ti", y aqui lo que espera es que el usuario entre en el pane y
/// dispare el despliegue. Es lo contrario de `⇧ merged`, que informa de un
/// desenlace y no pide nada.
///
/// # NOMBRA LA ACCION PENDIENTE, NO UN ESTADO ALCANZADO
///
/// Y no es una preferencia de redaccion: **ckan no despliega**. Lo que consta es
/// que hay un prompt escrito y una sesion abierta con el delante. El usuario fue
/// explicito al respecto: *"si veo una marca que parece «desplegado» y no lo esta,
/// me fio de algo que no paso"*. Tampoco dice "deploying", que afirmaria un
/// despliegue en curso que nadie ha lanzado.
///
/// LA FORMA VERBAL ES LO QUE DECIDE, y esto costo un hallazgo de auditoria. El
/// texto anterior era `⚑ deploy ready`, que admite DOS lecturas: *"listo para
/// desplegar"* (la correcta) y *"listo, ya esta"* (falsa). Y sobre una tarjeta cuyo
/// PR ya esta mergeado la segunda es la mas natural, porque el usuario viene de leer
/// `⇧ merged` y el paso siguiente en su cabeza es el despliegue. `ready to deploy`
/// solo tiene una lectura: el infinitivo nombra algo que TODAVIA no ha pasado.
///
/// Que la marca sea de la familia `⚑` lo mitigaba en parte —pide accion— pero **el
/// texto contradecia al simbolo, y el texto es lo que se lee**. Lo ata
/// `the_deploy_mark_never_reads_as_already_deployed`, que prohibe la CLASE de
/// palabras (`deployed`, `done`, `finished`, `complete`) en vez de comparar con el
/// literal nuevo: un test que solo compara con el literal no impide que el siguiente
/// lo vuelva a romper.
///
/// # LO QUE HAY DETRAS NO ES UN FLAG
///
/// La pinta `App::deploy_prepared`, que MIRA el disco (el prompt sigue escrito) y
/// el pane (sigue vivo). Un `bool` guardado se quedaria pegado en cuanto el usuario
/// cerrara el pane, que es como termina este flujo. Ver la decision 11 de T15.
///
/// Vive junto a las otras porque su longitud es el mismo supuesto fragil: tiene que
/// caber en la seccion mas estrecha (23 columnas de texto a 80x24). MEDIDO EN LA
/// PANTALLA DIBUJADA a 80x24: 17 columnas, 19 con el `⟳ ` de continuous delante. No
/// cambia el peor caso, que sigue siendo `⚑ merge unconfirmed` con 19 (21 con el
/// `⟳ `). Se mide con las demas en `every_review_mark_fits_the_narrowest_section`.
///
/// NO lleva la tecla dentro, igual que `⚑ polling stopped`: no cabe, y ademas aqui
/// lo que hay que hacer no es pulsar una tecla de ckan sino entrar en el pane.
///
/// Es `pub(crate)` por lo mismo que `MERGED_MARK`: la prueba que la mide EN LA
/// PANTALLA vive en `app.rs`, que es el unico sitio con el montaje capaz de llevar
/// una story hasta la preparacion. Un literal copiado alli seguiria en verde si el
/// texto cambiara aqui.
pub(crate) const DEPLOY_READY_MARK: &str = "⚑ ready to deploy";

/// Marca de una story con la comprobacion de produccion ABIERTA y esperando al
/// usuario.
///
/// FAMILIA `⚑` y no `⇧`, como las demas que piden accion: lo que espera es que el
/// usuario entre en el pane y LEA lo que la sesion reporta. `⇧` es para lo que
/// informa de un desenlace y no pide nada, y aqui todavia no hay desenlace.
///
/// # NOMBRA LA ACCION PENDIENTE, NO UN ESTADO ALCANZADO
///
/// Y esto es LA decision de la marca. Lo que consta es que hay un prompt escrito y
/// una sesion mirando produccion; NO consta que produccion este bien, ni que nadie
/// haya terminado de mirar. Por eso NO dice `checked`, `verified`, `done` ni `ok`:
/// las cuatro se leen como *"ya se comprobo y estaba correcto"*, que es
/// exactamente la clase de afirmacion que el usuario ya rechazo una vez —*"si veo
/// una marca que parece «desplegado» y no lo esta, me fio de algo que no paso"*—.
///
/// `checking prod` es un GERUNDIO: nombra algo EN CURSO, que es lo unico cierto.
/// La prohibicion se mide POR CLASE en
/// `the_prod_check_mark_never_reads_as_already_verified`, que prohibe la familia
/// de palabras en vez de comparar con el literal nuevo: *un test que solo compara
/// con el literal no impide que el siguiente lo vuelva a romper*.
///
/// # LO QUE HAY DETRAS NO ES UN FLAG
///
/// La pinta `App::prod_check_open`, que MIRA el disco (el prompt sigue escrito) y
/// el pane (sigue vivo). Un `bool` guardado se quedaria pegado en cuanto el
/// usuario cerrara el pane, que es como termina este flujo.
///
/// MEDIDO EN LA PANTALLA DIBUJADA a 80x24: 15 columnas, 17 con el `⟳ ` de
/// continuous delante. No cambia el peor caso, que sigue siendo
/// `⚑ merge unconfirmed` con 19 (21 con el `⟳ `). Se mide con las demas en
/// `every_review_mark_fits_the_narrowest_section`.
///
/// Es `pub(crate)` por lo mismo que las otras: la prueba que la mide EN LA PANTALLA
/// vive en `app.rs`, que es el unico sitio con el montaje capaz de llevar una story
/// hasta aqui. Un literal copiado alli seguiria en verde si el texto cambiara.
pub(crate) const PROD_CHECK_MARK: &str = "⚑ checking prod";

/// Ancho de la seccion mas estrecha que llega a dibujarse, en columnas.
///
/// A 80x24, que es el minimo que soportamos y el tamano tipico de un pane de
/// tmux, la cadena de recortes es: terminal 80 → outer block 78 → lane block 76
/// → un tercio por seccion = 25. La tarjeta gasta 2 columnas en la barra
/// lateral y su espacio, asi que al texto le quedan 23. Si la pista no cabe ahi
/// se corta a media palabra, que es peor que no decirla.
///
/// Solo lo usan las pruebas: el dibujado recibe el ancho real del `Layout`, y
/// cablearlo aqui seria duplicar una medida que ya existe. Vive de todos modos
/// porque es el supuesto que hace corta a la pista, y un test lo comprueba
/// contra el `Layout` de verdad para que no se quede obsoleto.
#[cfg(test)]
const NARROWEST_SECTION: usize = 25;

/// El tablero ENTERO dibujado a `w`x`h` y leido como texto plano.
///
/// Vive aqui y no dentro de `mod tests` porque lo usan DOS modulos: las pruebas
/// de dibujado de este fichero y las de `app.rs`, que son las unicas que tienen
/// el montaje e2e —Jira de mentira, `gh` de mentira, repo de verdad— capaz de
/// llevar una story hasta el merge. La regla que este proyecto paga cara es
/// MEDIR EN LA PANTALLA DIBUJADA y no en el estado, y sin esta funcion compartida
/// el unico sitio con el montaje completo no podria mirar la pantalla.
///
/// El `expect` esta permitido: es codigo de prueba (`#[cfg(test)]`), y un
/// `TestBackend` que no dibuja es un fallo del test, no un caso a manejar.
#[cfg(test)]
pub fn drawn_screen(app: &App, w: u16, h: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(w, h);
    let mut term = ratatui::Terminal::new(backend).expect("terminal de prueba");
    term.draw(|f| draw(f, app)).expect("debe dibujar");
    let buf = term.backend().buffer().clone();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// La pantalla dibujada SIN LA BARRA DE ESTADO: solo las TARJETAS.
///
/// Hay una clase de asercion que dice "la TARJETA no puede afirmar X", y con la
/// pantalla entera esa asercion mide ademas la lista de teclas que la barra pinta
/// abajo — que habla de lo que el usuario PUEDE hacer, no de lo que la tarjeta
/// afirma. Mezclarlas hacia que anadir una tecla tumbara un test de badges, que
/// es un rojo que miente sobre su causa.
///
/// Es la unica forma de preguntar "¿esta la TARJETA?", y la diferencia no es
/// cosmetica: MEDIDO con la sonda invertida, un test que buscaba `RM-9` y
/// `merged` en la pantalla ENTERA seguia en verde con la tarjeta borrada del
/// tablero, porque la barra de abajo dice `RM-9 · merged · card moved …`. O sea
/// que preguntaba por el AVISO y creia estar preguntando por la tarjeta — que es
/// justo la confusion que este tramo viene a arreglar, ya que el aviso se borra
/// en el refresco siguiente y la tarjeta es el rastro que dura.
///
/// La barra es la ULTIMA fila del area (`Constraint::Length(1)` al final del
/// `Layout` de `draw`); las dos ultimas lineas de la pantalla son esa fila y el
/// borde inferior del bloque exterior.
#[cfg(test)]
pub fn drawn_cards(app: &App, w: u16, h: u16) -> String {
    let full = drawn_screen(app, w, h);
    let lines: Vec<&str> = full.lines().collect();
    lines[..lines.len().saturating_sub(2)].join("\n")
}

/// SOLO LA BARRA DE ESTADO del tablero dibujado a `w`x`h`, sin el marco ni el
/// espacio de apertura: lo que el usuario LEE, en columnas.
///
/// Es hermana de `drawn_cards` y vive aqui por lo mismo: el unico modulo con el
/// montaje capaz de llevar una story hasta la PREPARACION del despliegue es
/// `app.rs`, y sin esto tendria que medir el ancho sobre `App::status` —la cadena
/// de entrada— en vez de sobre la pantalla. *Un texto que no se renderiza no
/// existe*, y la barra no hace wrap: lo que no cabe se descarta EN SILENCIO.
///
/// La barra es la penultima fila (la ultima es el borde inferior del bloque
/// exterior), igual que asume `drawn_cards` al quitar dos.
#[cfg(test)]
pub fn drawn_bar(app: &App, w: u16, h: u16) -> String {
    let screen = drawn_screen(app, w, h);
    let lines: Vec<&str> = screen.lines().collect();
    let bar = lines
        .get(lines.len().saturating_sub(2))
        .copied()
        .unwrap_or_default();
    // Fuera el `│` de cada lado y el espacio de apertura del `Span`.
    let inner: String = bar.chars().skip(2).collect();
    inner.trim_end_matches('│').to_string()
}

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();

    // El titulo dice de que tablero se trata: es lo que distingue de un vistazo
    // el tablero de stories del de sesiones, que comparten esqueleto justo para
    // no obligar a aprender otra interfaz.
    let title = match &app.source {
        Source::Tmux => format!(" CLAUDE KANBAN · {} sessions ", app.panes.len()),
        Source::Jira(j) => format!(" JIRA BOARD · {} ", projects(j.board.lanes.len())),
    };
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            title,
            Style::default().add_modifier(Modifier::BOLD),
        ));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let rows = Layout::vertical([
        Constraint::Length(1), // cabecera de columnas
        Constraint::Min(0),    // swimlanes
        Constraint::Length(1), // barra de estado
    ])
    .split(inner);

    draw_header(f, rows[0], app);
    draw_lanes(f, rows[1], app);
    draw_status(f, rows[2], app);

    match &app.mode {
        Mode::PromptEdit { idx, buf, .. } => draw_prompt_editor(f, area, idx.is_some(), buf),
        Mode::NoteEdit {
            doing, next, field, ..
        } => draw_note_editor(f, area, doing, next, *field),
        Mode::LaneRename { lane, buf } => draw_rename(f, area, *lane, buf, app),
        Mode::SendConfirm { targets, sel, .. } => draw_send(f, area, targets, *sel),
        Mode::StartConfirm(s) => draw_start_confirm(f, area, s),
        Mode::MergeConfirm(m) => draw_merge_confirm(f, area, m),
        Mode::PublishConfirm(p) => draw_publish_confirm(f, area, p),
        Mode::CleanupConfirm(c) => draw_cleanup_confirm(f, area, c),
        Mode::PrepareConfirm(p) => draw_prepare_confirm(f, area, p),
        Mode::ProdCheckConfirm(c) => draw_prod_check_confirm(f, area, c),
        Mode::Help => draw_help(f, area, app),
        Mode::Board => {}
    }
}

fn col_areas(area: Rect) -> Vec<Rect> {
    Layout::horizontal([
        Constraint::Percentage(33),
        Constraint::Percentage(33),
        Constraint::Percentage(34),
    ])
    .split(area)
    .to_vec()
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    for (i, a) in col_areas(area).iter().enumerate() {
        let active = app.col.idx() == i;
        let style = if active {
            Style::default()
                .fg(TEXT)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default().fg(HEAD_OFF)
        };
        let n = app.column_cells(Col::from_idx(i)).len();
        f.render_widget(
            Paragraph::new(format!(" {} · {} ", COL_TITLES[i], n)).style(style),
            *a,
        );
    }
}

/// Lineas que ocupa una tarjeta, para reservar el alto de la lane.
///
/// Una tarjeta de pane gasta ~6 (cabecera + titulo + nota + pie + blanca). Una
/// de story gasta 4 con el summary en una linea y 5 cuando se parte en dos, que
/// es lo normal en terminal estrecho: reservamos 5. MEDIDO a 90 columnas — con
/// 4 la ultima tarjeta de la lane perdia justo la marca del pane, que es uno de
/// los tres datos que la tarjeta existe para dar.
fn card_height(app: &App) -> u16 {
    match app.source {
        Source::Tmux => 6,
        Source::Jira(_) => 5,
    }
}

fn draw_lanes(f: &mut Frame, area: Rect, app: &App) {
    let sel_lane = app.selected().map(|(l, _)| l);
    let visible: Vec<usize> = match &app.source {
        // Mostramos toda lane con contenido en CUALQUIER columna, mas la lane de
        // la seleccion actual (para poder moverte a una vacia y verla).
        // Recorremos en el orden de pintado del usuario, no por indice de lane.
        Source::Tmux => app
            .store
            .lane_order
            .iter()
            .copied()
            .filter(|&l| {
                !app.prompts_in(l).is_empty()
                    || !app.panes_in(l, Col::InProgress).is_empty()
                    || !app.panes_in(l, Col::Waiting).is_empty()
                    || sel_lane == Some(l)
            })
            .collect(),
        // En Jira se pintan TODAS: un proyecto configurado sin stories tiene que
        // seguir viendose con sus columnas vacias. Esconderlo dejaria al usuario
        // sin saber si el proyecto esta vacio o si su mapeo no se leyo.
        Source::Jira(_) => app.lanes(),
    };

    if visible.is_empty() {
        let msg = match &app.source {
            Source::Tmux => "\n  Empty board. [n] creates your first prompt.",
            Source::Jira(_) => {
                "\n  No Jira projects configured. Add a [[mapping]] block per project\n  with jira_project and repo, then press [r]."
            }
        };
        f.render_widget(
            Paragraph::new(msg).style(Style::default().fg(FAINT)),
            area,
        );
        return;
    }

    // Altura NATURAL que pide cada lane segun su columna mas cargada. Ya no la
    // comprimimos para que quepa: si el total desborda la pantalla, hacemos
    // scroll vertical. Asi caben mas agentes de los que entran a la vez y cada
    // tarjeta conserva su tamano legible.
    // Ancho de una seccion (una de las tres columnas dentro de la lane), para
    // saber si el render la partira en dos sub-columnas y cuantas filas de
    // tarjeta ocupara entonces.
    let inner_w = area.width.saturating_sub(2);
    let sec_w = col_areas(Rect { x: 0, y: 0, width: inner_w, height: 1 })
        .first()
        .map(|r| r.width)
        .unwrap_or(inner_w);

    let want: Vec<u16> = visible
        .iter()
        .map(|&l| {
            // Filas de tarjeta de la seccion mas cargada: en dos columnas, N
            // tarjetas caben en ceil(N/2) filas, asi la lane no reserva de mas.
            let rows = section_rows(app.cards_in(l, Col::Todo), sec_w)
                .max(section_rows(app.cards_in(l, Col::InProgress), sec_w))
                .max(section_rows(app.cards_in(l, Col::Waiting), sec_w));
            // Lineas por tarjeta y 2 de borde. Suelo de 5 para que una lane
            // vacia se vea igualmente, que es el caso de un proyecto de Jira sin
            // stories.
            //
            // El techo es el ALTO DE LA PANTALLA y no un 26 fijo. Una lane mas
            // alta que el area nunca se puede ver entera, y como el scroll de
            // fuera desplaza lanes COMPLETAS, sus ultimas filas quedaban
            // inalcanzables: es lo que dejaba la seleccion fuera de pantalla con
            // 7 tarjetas a 80x24. Con el techo puesto aqui, lo que no cabe lo
            // resuelve el scroll DE DENTRO (`render_cards`), que si sigue al
            // cursor. Se conserva el 26 como tope superior para que en un
            // terminal muy alto una lane no se estire sin limite y las demas
            // queden fuera.
            let ceiling = area.height.max(5).min(26);
            ((rows as u16 * card_height(app)) + 2).clamp(5, ceiling)
        })
        .collect();

    // Coordenada Y (dentro del lienzo completo) donde empieza cada lane.
    let mut starts: Vec<u16> = Vec::with_capacity(visible.len());
    let mut acc = 0u16;
    for &h in &want {
        starts.push(acc);
        acc = acc.saturating_add(h);
    }
    let content_h = acc; // alto total de todas las lanes apiladas
    let avail = area.height;

    // Todo cabe: camino rapido sin scroll.
    if content_h <= avail {
        for (slot, &lane) in visible.iter().enumerate() {
            let r = Rect {
                x: area.x,
                y: area.y + starts[slot],
                width: area.width,
                height: want[slot],
            };
            if r.height >= 3 {
                draw_lane(f, r, app, lane);
            }
        }
        return;
    }

    // No cabe: calculamos el desplazamiento para que la lane seleccionada
    // quede entera en pantalla (scroll que sigue al cursor).
    let sel_slot = sel_lane.and_then(|sl| visible.iter().position(|&l| l == sl));
    let max_scroll = content_h - avail;
    let scroll = match sel_slot {
        Some(s) => {
            let top = starts[s];
            let bottom = top.saturating_add(want[s]);
            // Si la lane se sale por abajo, alinea su borde inferior con el area.
            // Si se sale por arriba, alinea su borde superior. En medio, no toca.
            let mut sc = 0u16;
            if bottom > avail {
                sc = bottom - avail;
            }
            if top < sc {
                sc = top;
            }
            sc.min(max_scroll)
        }
        None => 0,
    };

    // Pintamos sobre un lienzo propio del alto TOTAL del contenido y luego
    // copiamos al frame solo la franja visible [scroll, scroll+avail). Es la
    // via limpia de scroll en ratatui: los widgets recortan a su Rect, pero un
    // Rect no admite Y negativa, asi que desplazamos por copia de buffer.
    let canvas = Rect {
        x: area.x,
        y: 0,
        width: area.width,
        height: content_h,
    };
    let mut buf = Buffer::empty(canvas);
    for (slot, &lane) in visible.iter().enumerate() {
        let r = Rect {
            x: area.x,
            y: starts[slot],
            width: area.width,
            height: want[slot],
        };
        if r.height >= 3 {
            draw_lane_buf(&mut buf, r, app, lane);
        }
    }

    // Copiamos la ventana visible al buffer del frame.
    let dst = f.buffer_mut();
    for row in 0..avail {
        let src_y = scroll + row;
        let dst_y = area.y + row;
        for col in 0..area.width {
            let x = area.x + col;
            let cell = buf[(x, src_y)].clone();
            dst[(x, dst_y)] = cell;
        }
    }

    // Indicadores de que hay mas contenido fuera de pantalla. El ancho sale de
    // `MORE_W` y no de un 7 a pelo para que esta marca y la del scroll de
    // columna se muevan juntas: comparten texto, y si una se ajusta sola las
    // dos quedan desalineadas.
    if scroll > 0 {
        let s = Span::styled(MORE_UP, Style::default().fg(FAINT));
        dst.set_span(area.x + area.width.saturating_sub(MORE_W), area.y, &s, MORE_W);
    }
    if scroll < max_scroll {
        let s = Span::styled(MORE_DOWN, Style::default().fg(FAINT));
        dst.set_span(
            area.x + area.width.saturating_sub(MORE_W),
            area.y + avail.saturating_sub(1),
            &s,
            MORE_W,
        );
    }
}

fn draw_lane(f: &mut Frame, area: Rect, app: &App, lane: usize) {
    draw_lane_buf(f.buffer_mut(), area, app, lane);
}

/// Pinta una lane sobre un buffer arbitrario. Separado de `draw_lane` para
/// poder reutilizarlo tanto contra el frame como contra el lienzo de scroll.
fn draw_lane_buf(buf: &mut Buffer, area: Rect, app: &App, lane: usize) {
    // El color agrupa por lane. En Jira el indice de lane es su posicion, y hay
    // un proyecto por `[[mapping]]`: el modulo evita desbordar la paleta si
    // algun dia hay mas proyectos que colores.
    let color = LANE_COLORS[lane % LANE_COLORS.len()];
    let label = match &app.source {
        Source::Tmux => app.store.lane_label(lane),
        Source::Jira(j) => match j.board.lanes.get(lane) {
            Some(l) => l.label(),
            None => String::new(),
        },
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(color))
        .title(Span::styled(
            format!(" {} ", label),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));

    // Un proyecto que no se pudo cargar sigue pintando su swimlane, con el
    // motivo en el borde inferior. Desaparecer seria peor: el usuario no sabria
    // que ese proyecto existe y esta fallando, solo que no lo ve.
    if let Source::Jira(j) = &app.source {
        if let Some(err) = j.board.lanes.get(lane).and_then(|l| l.error.as_deref()) {
            block = block.title_bottom(Span::styled(
                format!(" failed: {} ", err),
                Style::default().fg(Color::Yellow),
            ));
        }
    }

    let inner = block.inner(area);
    block.render(area, buf);

    let cols = col_areas(inner);
    for ci in 0..3 {
        let col = Col::from_idx(ci);
        draw_section(buf, cols[ci], app, lane, col, color);
    }
}

/// Ancho minimo de una seccion para partirla en dos sub-columnas. Cada
/// sub-columna se queda con ~la mitad; por debajo de esto no daria tarjetas
/// legibles y mantenemos una sola pila vertical.
const TWO_COL_MIN: u16 = 76;

/// Cuantas sub-columnas usar en una seccion de este ancho.
fn section_cols(width: u16) -> usize {
    if width >= TWO_COL_MIN {
        2
    } else {
        1
    }
}

/// Sub-columnas por seccion dado el ancho TOTAL del terminal. La navegacion lo
/// usa para saber cuando ←→ cambia de sub-columna en vez de saltar de seccion.
/// Reproduce la cadena de recortes del dibujado: outer block (−2) → lane
/// block (−2) → una de las tres secciones (~33%).
pub fn section_cols_for_terminal(term_width: u16) -> usize {
    let inner_lane = term_width.saturating_sub(2).saturating_sub(2);
    let sec_w = col_areas(Rect {
        x: 0,
        y: 0,
        width: inner_lane,
        height: 1,
    })
    .first()
    .map(|r| r.width)
    .unwrap_or(inner_lane);
    section_cols(sec_w)
}

/// Filas de tarjeta que ocupa una seccion de `n` tarjetas al ancho dado.
/// Con dos sub-columnas, N tarjetas caben en ceil(N/2) filas.
pub fn section_rows(n: usize, width: u16) -> usize {
    let ncol = section_cols(width);
    n.div_ceil(ncol)
}

/// Dibuja una seccion (TODO / IN PROGRESS / WAITING) de una lane. Si es ancha,
/// reparte las tarjetas en dos sub-columnas: la primera mitad (redondeando
/// hacia arriba) baja por la izquierda y el resto por la derecha, de modo que
/// el recorrido visual coincide con el orden lineal de navegacion ↑↓.
fn draw_section(buf: &mut Buffer, area: Rect, app: &App, lane: usize, col: Col, color: Color) {
    // Indices de las tarjetas de esta seccion, en el mismo orden que usa la
    // navegacion (column_cells recorre las mismas listas en este orden).
    let idxs: Vec<usize> = match &app.source {
        Source::Tmux => {
            if col == Col::Todo {
                app.prompts_in(lane)
            } else {
                app.panes_in(lane, col)
            }
        }
        // Las stories ya vienen agrupadas por lane y columna: aqui el indice es
        // la posicion dentro de la seccion.
        Source::Jira(j) => (0..j.board.stories(lane, col).len()).collect(),
    };

    let render_card = |i: usize, w: u16| -> Vec<Line<'static>> {
        match &app.source {
            Source::Tmux if col == Col::Todo => prompt_card(app, lane, i, color, w),
            Source::Tmux => pane_card(app, lane, i, col, color, w),
            Source::Jira(j) => story_card(app, &j.board, lane, i, col, color, w),
        }
    };

    // Cual de las tarjetas de esta seccion es la seleccionada, si alguna. Es lo
    // que decide el scroll de la sub-columna: sin esto, la seleccion se iba
    // fuera de pantalla y la siguiente tecla actuaba sobre una tarjeta que el
    // usuario NO estaba viendo (con `s`, eso es arrancar la story equivocada).
    let sel_at = |list: &[usize]| -> Option<usize> {
        list.iter()
            .position(|&i| is_sel(app, lane, i, col))
    };

    if section_cols(area.width) < 2 || idxs.len() < 2 {
        render_cards(buf, area, &idxs, sel_at(&idxs), |i, w| render_card(i, w));
        return;
    }

    // Dos sub-columnas con un canal de 1 celda entre ellas.
    let gap = 1u16;
    let half = (area.width.saturating_sub(gap)) / 2;
    let left = Rect { x: area.x, y: area.y, width: half, height: area.height };
    let right = Rect {
        x: area.x + half + gap,
        y: area.y,
        width: area.width - half - gap,
        height: area.height,
    };

    // Primera mitad (redondeando hacia arriba) a la izquierda; el resto a la
    // derecha. Asi ↑↓, que va en orden lineal, baja la izquierda y sigue por
    // la derecha.
    let split = idxs.len().div_ceil(2);
    let (l, r) = idxs.split_at(split);

    // Cada sub-columna scrollea por su cuenta: son dos pilas independientes y la
    // seleccion solo esta en una de las dos. Desplazar las dos a la vez moveria
    // tarjetas que el usuario no ha tocado.
    render_cards(buf, left, l, sel_at(l), |i, w| render_card(i, w));
    render_cards(buf, right, r, sel_at(r), |i, w| render_card(i, w));
}

/// Pinta una pila de tarjetas dentro de `area`, desplazandola lo justo para que
/// la seleccionada quepa ENTERA en pantalla.
///
/// El scroll de las swimlanes (`draw_lanes`) ya hacia esto ENTRE lanes; esto lo
/// hace DENTRO de una. Faltaba, y el fallo estaba REPRODUCIDO: con 7 tarjetas en
/// TODO a 80x24, tras `Down`x5 no habia ninguna tarjeta marcada en pantalla pero
/// `c` contestaba sobre una de ellas. La regla de la guia es que si una accion
/// mueve algo el foco la sigue, y su corolario es que el foco tiene que estar
/// VISIBLE: una seleccion fuera de pantalla hace que la siguiente tecla actue
/// sobre algo que el usuario no ve.
///
/// El desplazamiento se mide en LINEAS YA RENDERIZADAS y no en tarjetas por una
/// altura fija: el summary de una story se parte en una o en dos lineas segun el
/// ancho, asi que multiplicar por `card_height` dejaria la tarjeta seleccionada
/// medio cortada justo en el terminal estrecho, que es donde esto hace falta.
///
/// Sin seleccion no se desplaza nada: las otras dos secciones de la lane, y las
/// lanes que no tienen el cursor, se quedan mostrando sus primeras tarjetas, que
/// es lo que el usuario espera de una columna que no esta tocando.
///
/// Lo que la columna esconde se DICE, con la misma marca `▲ more` / `▼ more` que
/// el scroll de swimlanes (`draw_lanes`): el usuario ya sabe que significa, y dos
/// vocabularios para el mismo hecho serian dos cosas que aprender. Hasta la ronda
/// 7 la columna no se desplazaba y no podia esconder nada; desde que se desplaza,
/// callarlo es un descarte silencioso — MEDIDO: 15 tarjetas, 9 visibles, 4
/// escondidas arriba y ningun aviso.
///
/// Cada marca se lleva una fila ENTERA del area, y esa reserva NO depende de que
/// esta columna tenga la seleccion. Estamparla encima de lo ya pintado, que es lo
/// que se hacia antes, se comia texto de las columnas sin seleccion —MEDIDO a
/// 80x24 con las tres pobladas: `hasta el borde d▼ more`, con `erecho` borrado—,
/// que es el mismo descarte silencioso que la marca venia a evitar.
fn render_cards<F>(
    buf: &mut Buffer,
    area: Rect,
    idxs: &[usize],
    sel: Option<usize>,
    render_card: F,
) where
    F: Fn(usize, u16) -> Vec<Line<'static>>,
{
    let cards: Vec<Vec<Line<'static>>> = idxs.iter().map(|&i| render_card(i, area.width)).collect();
    let total: usize = cards.iter().map(|c| c.len()).sum();
    let height = area.height as usize;
    // La marca solo se puede pintar si cabe a lo ancho; si no cabe, no se
    // reserva fila para ella, porque una fila en blanco no avisa de nada y en
    // una caja tan estrecha el sitio hace mas falta para la tarjeta.
    let can_mark = area.width >= MORE_W;

    // Dependencia circular: la marca depende del desplazamiento y el
    // desplazamiento del alto que dejen las marcas. Se corta iterando sobre la
    // decision hasta que se estabiliza. Dos vueltas bastan —cada marca solo
    // puede aparecer, nunca desaparecer, al encoger la ventana— pero el bucle
    // se deja acotado para no depender de esa demostracion.
    let (mut up, mut down) = (false, false);
    let mut scroll = 0usize;
    for _ in 0..3 {
        // Filas realmente disponibles para tarjetas: el area menos las que se
        // llevan las marcas ya decididas.
        let reserved = usize::from(up) + usize::from(down);
        let avail = height.saturating_sub(reserved);
        scroll = match sel {
            // Primero el desplazamiento minimo que mete la tarjeta ENTERA: si
            // se sale por abajo se alinea su borde inferior con la ventana, y
            // si se sale por arriba el superior. En medio no se toca, para que
            // moverse entre tarjetas visibles no haga saltar la pantalla.
            Some(s) => {
                let top: usize = cards.iter().take(s).map(|c| c.len()).sum();
                let bottom = top + cards.get(s).map(|c| c.len()).unwrap_or(0);
                let mut sc = bottom.saturating_sub(avail);
                if top < sc {
                    sc = top;
                }
                sc
            }
            None => 0,
        };
        let (nu, nd) = if can_mark {
            (scroll > 0, scroll + avail < total)
        } else {
            (false, false)
        };
        if (nu, nd) == (up, down) {
            break;
        }
        up = nu;
        down = nd;
    }

    // El area de contenido excluye las filas de las marcas. Asi la marca cae
    // SIEMPRE sobre fila libre, tenga o no seleccion esta columna, y nunca
    // sobre texto de una tarjeta.
    let content = Rect {
        x: area.x,
        y: area.y + u16::from(up),
        width: area.width,
        height: area
            .height
            .saturating_sub(u16::from(up) + u16::from(down)),
    };
    let items: Vec<Line<'static>> = cards.into_iter().flatten().collect();
    // `u16` porque es lo que pide `Paragraph::scroll`. Una pila que no cabe en
    // 65535 lineas no existe: la limita el numero de stories de un proyecto.
    Paragraph::new(items)
        .scroll((scroll.min(u16::MAX as usize) as u16, 0))
        .render(content, buf);

    if can_mark {
        let x = area.x + area.width - MORE_W;
        if up {
            let s = Span::styled(MORE_UP, Style::default().fg(FAINT));
            buf.set_span(x, area.y, &s, MORE_W);
        }
        if down {
            let s = Span::styled(MORE_DOWN, Style::default().fg(FAINT));
            buf.set_span(x, area.y + area.height - 1, &s, MORE_W);
        }
    }
}

/// Marca si esta tarjeta es la seleccionada ahora mismo.
fn is_sel(app: &App, lane: usize, idx: usize, col: Col) -> bool {
    app.col == col && app.selected() == Some((lane, idx))
}

fn bar(selected: bool, color: Color) -> Span<'static> {
    if selected {
        Span::styled("▐", Style::default().fg(color).add_modifier(Modifier::BOLD))
    } else {
        Span::styled("▏", Style::default().fg(color))
    }
}

fn wrap(text: &str, w: usize) -> Vec<String> {
    let w = w.max(8);
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut cur = String::new();
        for word in raw.split_whitespace() {
            if cur.is_empty() {
                cur = word.to_string();
            } else if cur.chars().count() + 1 + word.chars().count() <= w {
                cur.push(' ');
                cur.push_str(word);
            } else {
                out.push(std::mem::take(&mut cur));
                cur = word.to_string();
            }
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn prompt_card(app: &App, lane: usize, i: usize, color: Color, w: u16) -> Vec<Line<'static>> {
    let sel = is_sel(app, lane, i, Col::Todo);
    let text = &app.store.prompts[i].text;
    let inner_w = w.saturating_sub(3) as usize;
    let lines = wrap(text, inner_w);

    let base = if sel {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(DIM)
    };

    let mut out: Vec<Line> = lines
        .iter()
        .take(4)
        .map(|l| Line::from(vec![bar(sel, color), Span::raw(" "), Span::styled(l.clone(), base)]))
        .collect();
    if lines.len() > 4 {
        out.push(Line::from(vec![
            bar(sel, color),
            Span::styled(" …", Style::default().fg(FAINT)),
        ]));
    }
    out.push(Line::from(""));
    out
}

fn pane_card(app: &App, lane: usize, i: usize, col: Col, color: Color, w: u16) -> Vec<Line<'static>> {
    let sel = is_sel(app, lane, i, col);
    let p = &app.panes[i];
    let inner_w = w.saturating_sub(3) as usize;

    let head_style = if sel {
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(TEXT)
    };

    let mut head = vec![
        bar(sel, color),
        Span::raw(" "),
        Span::styled(p.window.clone(), head_style),
        Span::styled(format!("  {}", p.loc), Style::default().fg(FAINT)),
    ];
    // Distintivo del modo continuous: ckan reactiva la sesion cuando se para.
    if app.store.is_continuous(&p.id) {
        head.push(Span::styled(
            "  ⟳ cont",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }
    // La sesion paro el modo continuous porque necesita algo de ti. En amarillo
    // porque no es un error: es una peticion esperando respuesta.
    if app.store.is_blocked(&p.id) {
        head.push(Span::styled(
            "  ⚑ needs you",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let mut out = vec![Line::from(head)];

    // Titulo que Claude se autoasigna.
    for l in wrap(&p.title, inner_w).into_iter().take(2) {
        out.push(Line::from(vec![
            bar(sel, color),
            Span::raw(" "),
            Span::styled(l, Style::default().fg(DIM)),
        ]));
    }

    // Nota del usuario: que hace y que espera despues.
    match app.store.notes.get(&p.id) {
        Some(n) if !n.doing.is_empty() || !n.next.is_empty() => {
            if !n.doing.is_empty() {
                for (k, l) in wrap(&n.doing, inner_w.saturating_sub(2)).into_iter().take(2).enumerate() {
                    out.push(Line::from(vec![
                        bar(sel, color),
                        Span::styled(
                            if k == 0 { " ▸ " } else { "   " },
                            Style::default().fg(Color::Cyan),
                        ),
                        Span::styled(l, Style::default().fg(TEXT)),
                    ]));
                }
            }
            if !n.next.is_empty() {
                for (k, l) in wrap(&n.next, inner_w.saturating_sub(2)).into_iter().take(2).enumerate() {
                    out.push(Line::from(vec![
                        bar(sel, color),
                        Span::styled(
                            if k == 0 { " ↳ " } else { "   " },
                            Style::default().fg(FAINT),
                        ),
                        Span::styled(l, Style::default().fg(DIM)),
                    ]));
                }
            }
        }
        _ => out.push(Line::from(vec![
            bar(sel, color),
            Span::styled(" · no note", Style::default().fg(FAINT)),
        ])),
    }

    // Pie: tiempo en estado + aviso de nota rancia.
    let mut foot: Vec<Span> = vec![bar(sel, color), Span::raw(" ")];
    let el = app.elapsed(&p.id);
    let long_wait = p.state == State::Waiting && el.map(|e| e >= STALE_SECS).unwrap_or(false);
    if long_wait {
        foot.push(Span::styled("⚠ ", Style::default().fg(Color::Yellow)));
    }
    foot.push(Span::styled(
        el.map(fmt_dur).unwrap_or_else(|| "--".into()),
        Style::default().fg(if long_wait {
            Color::Yellow
        } else {
            FAINT
        }),
    ));
    if let Some(n) = app.store.notes.get(&p.id) {
        let age = now().saturating_sub(n.touched);
        if age >= STALE_SECS && (!n.doing.is_empty() || !n.next.is_empty()) {
            foot.push(Span::styled(
                format!(" · note {}", fmt_dur(age)),
                Style::default().fg(FAINT),
            ));
        }
    }
    out.push(Line::from(foot));
    out.push(Line::from(""));
    out
}

/// Tarjeta de una story de Jira. Hermana de `pane_card`: misma estructura de
/// `Vec<Line>` y mismo `wrap()`, para que `draw_section` las pinte igual y no
/// haya dos maneras de dibujar una tarjeta.
///
/// Muestra las tres cosas que el usuario necesita: la clave (que es como se
/// llama a la story en cualquier otro sitio), el NOMBRE REAL del estado (porque
/// la cabecera de columna es generica y agrupa varios) y la marca del pane.
#[allow(clippy::too_many_arguments)]
fn story_card(
    app: &App,
    board: &crate::jira_board::JiraBoard,
    lane: usize,
    i: usize,
    col: Col,
    color: Color,
    w: u16,
) -> Vec<Line<'static>> {
    let Some(s) = board.stories(lane, col).get(i) else {
        return Vec::new();
    };
    let sel = is_sel(app, lane, i, col);
    let inner_w = w.saturating_sub(3) as usize;

    let key_style = if sel {
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(TEXT)
    };

    // Cabecera: clave bien visible y el nombre real del estado a su lado.
    let head = vec![
        bar(sel, color),
        Span::raw(" "),
        Span::styled(s.key.clone(), key_style),
        Span::styled(
            format!("  [{}]", s.status),
            Style::default().fg(status_color(col)),
        ),
    ];
    let mut out = vec![Line::from(head)];

    let base = if sel {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(DIM)
    };
    for l in wrap(&s.summary, inner_w).into_iter().take(2) {
        out.push(Line::from(vec![
            bar(sel, color),
            Span::raw(" "),
            Span::styled(l, base),
        ]));
    }

    // Marca del pane: la informacion que da valor a ckan hoy (saber de un
    // vistazo que sesion te necesita) y que no se puede perder ahora que las
    // columnas las ocupa el workflow de Jira.
    //
    // El dato de "este estado ya es de desarrollo" se calcula AQUI, donde esta
    // la story, y se le pasa hecho a `pane_mark`: dibujar no es sitio para
    // decidir nada sobre el workflow.
    let dev = crate::orchestrator::is_dev_state(&s.status);
    out.push(Line::from(pane_mark(app, &s.key, dev, sel, color)));
    out.push(Line::from(""));
    out
}

/// Color del nombre del estado, por la columna en la que cae. Repite el codigo
/// de color de la cabecera para que el ojo relacione tarjeta y columna sin leer.
fn status_color(col: Col) -> Color {
    match col {
        Col::Todo => FAINT,
        Col::InProgress => Color::Cyan,
        Col::Waiting => Color::Yellow,
    }
}

/// Los spans de la marca de estado del pane de una story.
///
/// "no pane yet" no es un fallo: significa que esa story no tiene trabajo en
/// marcha todavia, y se dice tal cual en vez de dejar la linea en blanco, que
/// pareceria un dato que falta. Es ademas la invitacion a pulsar `s`.
///
/// `dev` dice si el estado de la story ya es de desarrollo. Sin pane y en un
/// estado de desarrollo la tarjeta esta huerfana: alguien rechazo el dialogo de
/// confianza o cerro el pane, y Jira se quedo movido. Ese caso lleva la pista de
/// `s` PEGADA A LA TARJETA y no solo en la ayuda, porque la ayuda se trunca a
/// 80x24 y ckan vive dentro de tmux, donde los panes son estrechos. En `To Do`
/// no tener pane es lo normal y no se dice nada: convertir el caso corriente en
/// un aviso quitaria valor al aviso de verdad.
///
/// La pista SOLO sale con `StoryPane::None`, o sea cuando el pane no existe de
/// verdad. Un pane vivo que aun no ha pintado marca (`Silent`) es el caso mas
/// frecuente justo despues de arrancar, y decirle ahi al usuario que pulse `s`
/// le haria abrir un segundo pane sobre el mismo worktree.
fn pane_mark(app: &App, key: &str, dev: bool, sel: bool, color: Color) -> Vec<Span<'static>> {
    let mut out = vec![bar(sel, color), Span::raw(" ")];
    // Mismo distintivo que en el tablero de tmux, y a proposito el MISMO simbolo:
    // es el mismo modo sobre el mismo pane, visto desde otra tarjeta. Inventar
    // aqui otra marca haria creer que son dos cosas distintas.
    //
    // Va DELANTE del estado del pane y no detras: el estado ya se lleva el `loc`
    // detras, y colgar la marca al final la dejaria fuera de la tarjeta en cuanto
    // la sub-columna se estrecha, que es lo normal a 80 columnas.
    if continuous_here(app, key) {
        out.push(Span::styled(
            "⟳ ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }
    // El aviso de bloqueo se decide ANTES del `match` sobre el pane, y no dentro
    // de la rama `Marked`, porque no depende de que el pane haya pintado marca:
    // depende de si SU ID esta anotado como bloqueado. Es exactamente la misma
    // resolucion que hace `continuous_here` aqui arriba, y por el mismo motivo.
    //
    // El defecto que arregla, REPRODUCIDO: una sesion parada en el dialogo de
    // confianza de Claude conserva el titulo del shell, asi que su pane sale
    // `Silent`; se bloqueaba bien en Jira y la tarjeta seguia diciendo
    // "· session open". Y ese es justo el caso que mas importa, porque es el que
    // se bloquea ANTES de pintar su marca. La barra se sobrescribe en el
    // siguiente refresco: el badge es el unico rastro que dura.
    if blocked_here(app, key) {
        out.push(Span::styled(
            "⚑ needs you",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // LA COMPROBACION DE PRODUCCION GANA AL DESPLIEGUE PREPARADO, por lo mismo que
    // aquel gana al merge: es un paso MAS ADELANTE en el mismo recorrido. El
    // recorrido es preparar -> desplegar -> comprobar, asi que una story con la
    // comprobacion abierta ya paso por la preparacion, y `⚑ ready to deploy`
    // esconderia lo que esta pasando AHORA.
    //
    // Los dos panes viven a la vez —por eso el registro los separa con
    // `store::PaneKind`— asi que este orden no es teorico: es el caso normal.
    //
    // Y por eso es `⚑` y no `⇧`: lo que espera es que el usuario lea el informe.
    // La frase es un GERUNDIO —algo EN CURSO— y no "checked" ni "verified", que se
    // leerian como "ya se comprobo y estaba bien". Ver `PROD_CHECK_MARK`.
    //
    // Sigue perdiendo contra el bloqueo de la sesion, igual que todas: eso es lo
    // que esta parado AHORA.
    //
    // SE DECIDE MIRANDO EL DISCO Y EL PANE (`App::prod_check_open`), no un flag.
    if app.prod_check_open(key) {
        out.push(Span::styled(
            PROD_CHECK_MARK,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // EL DESPLIEGUE PREPARADO GANA AL MERGE, y es la unica marca que lo hace.
    //
    // El motivo es el mismo por el que el merge gana a las cuatro de review: es un
    // paso MAS ADELANTE en el mismo recorrido. `⇧ merged` dice que el Pull Request
    // esta dentro; esto dice que ademas hay una sesion abierta esperando a que el
    // usuario dispare el despliegue. Dejar ganar a `⇧ merged` esconderia lo unico
    // que pide trabajo, que es exactamente el defecto que `⚑ merge unconfirmed` ya
    // pago contra `⇧ approved`.
    //
    // Y por eso es `⚑` y no `⇧`: el `⚑` significa "algo espera por ti", y aqui lo
    // que espera es el usuario. La frase es "ready to deploy" —un infinitivo, o sea
    // algo que TODAVIA no ha pasado— y NO "deployed", "deploying" ni el "deploy
    // ready" que tenia antes, que se leia igual de bien como "listo, ya esta". Nada
    // se ha desplegado y ckan no va a desplegar nada. El usuario fue explicito —
    // *"si veo una marca que parece «desplegado» y no lo esta, me fio de algo que no
    // paso"*. Ver `DEPLOY_READY_MARK`.
    //
    // Sigue perdiendo contra el bloqueo de la sesion, igual que todas: eso es lo
    // que esta parado AHORA.
    //
    // SE DECIDE MIRANDO EL DISCO Y EL PANE (`App::deploy_prepared`), no un flag
    // guardado: un flag se quedaria pegado en cuanto el usuario cerrara el pane a
    // mano, que es literalmente como termina este flujo.
    if app.deploy_prepared(key) {
        out.push(Span::styled(
            DEPLOY_READY_MARK,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // EL MERGE GANA A TODAS LAS DEMAS MARCAS DEL PULL REQUEST, incluido el aviso
    // de polling parado, y es el unico que lo hace. El motivo es que es el FINAL
    // del recorrido: `⇧ PR open`, `⚑ review changes`, `⇧ approved` y
    // `⚑ polling stopped` hablan de lo que puede pasarle todavia a ese PR, y aqui
    // ya no puede pasarle nada. Que ckan haya dejado de mirar deja de ser una
    // noticia cuando no queda nada que mirar, y `⚑ polling stopped` pediria al
    // usuario que restaurara un worktree para vigilar un PR ya cerrado.
    //
    // Sigue perdiendo contra el bloqueo de la sesion, igual que todas: eso es lo
    // que esta parado AHORA. Y se resuelve por CLAVE DE STORY, no por el pane: el
    // pane de una story mergeada esta cerrado casi por definicion.
    if app.store.is_merged(key) {
        out.push(Span::styled(
            MERGED_MARK,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // LA DUDA DEL MERGE gana a todo lo que viene detras, y solo pierde contra el
    // bloqueo de la sesion y contra el merge que SI consta.
    //
    // Gana porque es lo UNICO irrenunciable que la tarjeta puede decir: que la
    // operacion irreversible pudo haberse hecho y hay que ir a mirar GitHub. Las de
    // detras hablan de lo que se sabe del Pull Request —`⇧ approved` es la que
    // estaba puesta cuando esto pasa— y ninguna de ellas menciona que hay un merge
    // en el aire; dejarlas ganar era exactamente el defecto: la tarjeta seguia
    // diciendo `⇧ approved` mientras el unico aviso se perdia en la barra.
    //
    // Y pierde contra `⇧ merged` sin que haya que ordenarlo aqui: `set_merged`
    // retira la duda en la misma llamada, asi que las dos no pueden estar puestas a
    // la vez. Este orden solo lo hace inofensivo si alguna vez lo estuvieran.
    //
    // Se resuelve por CLAVE DE STORY como las demas: el pane de una story publicada
    // suele estar cerrado mucho antes de que llegue el merge.
    if app.store.merge_unconfirmed(key) {
        out.push(Span::styled(
            MERGE_UNCONFIRMED_MARK,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // El polling PARADO gana a las tres marcas de review que vienen detras, y el
    // motivo es que las CONTRADICE: `⇧ PR open`, `⚑ review changes` y `⇧ approved`
    // dicen lo que se sabe del Pull Request, y esto dice que ckan YA NO ESTA
    // MIRANDO — o sea que ninguna de las tres se va a actualizar nunca mas. Dejar
    // ganar a `⇧ PR open` era exactamente el defecto: la tarjeta afirmaba que
    // habia PR abierto mientras el polling llevaba muerto desde que se borro el
    // worktree.
    //
    // Solo pierde contra el bloqueo de la sesion y contra el merge, por lo mismo
    // que las demas: eso es lo que esta parado AHORA, y aquello es el final del
    // recorrido. Y se resuelve por CLAVE DE STORY, no por el pane: aqui el pane no
    // existe casi por definicion.
    if app.store.polling_stopped(key) {
        out.push(Span::styled(
            POLLING_STOPPED_MARK,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // Cambios pedidos: pegado al bloqueo y con su MISMA familia visual, porque
    // para el usuario es la misma noticia —algo espera por ti— y por eso gana a
    // todo lo que viene detras. Solo pierde contra el bloqueo de la sesion, que es
    // lo que esta parado AHORA mismo.
    //
    // Se resuelve por CLAVE DE STORY contra el registro (ver `changes_here`), no
    // por el pane: el pane de una story publicada suele estar cerrado, y ese es
    // justo el caso mas frecuente de este badge.
    if app.store.wants_changes(key) {
        out.push(Span::styled(
            CHANGES_MARK,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // Y la aprobacion, DELANTE de `⇧ PR open` porque la sustituye: las dos hablan
    // del mismo Pull Request y esta es la noticia mas nueva. Detras de los dos
    // avisos de arriba porque no pide nada a nadie.
    if app.store.is_approved(key) {
        out.push(Span::styled(
            APPROVED_MARK,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    // La marca de publicada va DESPUES del bloqueo y antes del estado del pane.
    // El orden importa y es deliberado: un bloqueo es lo que te pide algo AHORA,
    // asi que gana; pero "hay PR abierto" gana al estado del pane, porque el pane
    // de una story publicada suele estar parado o cerrado y `✳ waiting for you`
    // o `· no pane` taparian la unica noticia que la tarjeta tiene que dar.
    //
    // Se resuelve por ID contra el registro (ver `published_here`), no por la
    // marca del titulo.
    if published_here(app, key) {
        out.push(Span::styled(
            PUBLISHED_MARK,
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
        return out;
    }
    match app.pane_for_story(key) {
        StoryPane::Marked(p) if p.state == State::Working => {
            out.push(Span::styled(
                "⏳ working",
                Style::default().fg(Color::Cyan),
            ));
            out.push(Span::styled(
                format!("  {}", p.loc),
                Style::default().fg(FAINT),
            ));
        }
        StoryPane::Marked(p) => {
            out.push(Span::styled(
                "✳ waiting for you",
                Style::default().fg(Color::Green),
            ));
            out.push(Span::styled(
                format!("  {}", p.loc),
                Style::default().fg(FAINT),
            ));
        }
        // El pane existe pero todavia no dice que hace. Se anuncia como sesion
        // abierta y sin estado, que es la verdad: afirmar `working` o `waiting`
        // aqui seria inventarse cual de los dos.
        //
        // No lleva `loc`: esa columna sale de `list_claude_panes`, que es
        // precisamente la lista en la que este pane aun no esta. Poner el
        // `pane_id` en su lugar no ayuda a nadie a llegar al pane y ademas
        // gastaria las columnas que hacen que el texto quepa entero a 80.
        StoryPane::Silent => out.push(Span::styled(
            SILENT_MARK,
            Style::default().fg(Color::Cyan),
        )),
        // Sin pane y ya en desarrollo: la tarjeta esta huerfana y `s` la
        // re-arranca sin volver a mover nada en Jira.
        StoryPane::None if dev => {
            out.push(Span::styled(ORPHAN_MARK, Style::default().fg(Color::Yellow)));
            out.push(Span::styled(
                ORPHAN_KEY,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
            out.push(Span::styled(ORPHAN_TAIL, Style::default().fg(Color::Yellow)));
        }
        StoryPane::None => out.push(Span::styled(
            "· no pane yet",
            Style::default().fg(FAINT),
        )),
    }
    out
}

/// Si la sesion que atiende a una story tiene el modo continuous encendido.
///
/// Pregunta por el pane y no por la story porque el modo se guarda por
/// `pane_id`: es el pane el que recibe los nudges, y la tarjeta solo es desde
/// donde se mira. Un pane `Silent` cuenta igual que uno con marca — el modo esta
/// encendido aunque todavia no sepamos que hace la sesion — y por eso se resuelve
/// contra el registro y no contra la lista de panes con marca.
fn continuous_here(app: &App, key: &str) -> bool {
    match app.pane_for_story(key) {
        StoryPane::Marked(p) => app.store.is_continuous(&p.id),
        StoryPane::Silent | StoryPane::None => match &app.source {
            Source::Jira(j) => j
                .assignments
                .for_story(key)
                .is_some_and(|a| app.store.is_continuous(&a.pane_id)),
            Source::Tmux => false,
        },
    }
}

/// Si la sesion que atiende a una story dijo que necesita algo de ti.
///
/// Copia deliberada de la forma de `continuous_here`, y no otra distinta: las
/// dos preguntas son la misma —"que dice el registro del pane de esta story"— y
/// las dos cosas se guardan por `pane_id`. Tenerlas escritas igual es lo que
/// hace evidente que un pane `Silent` cuenta en las DOS; era esa asimetria, con
/// `continuous_here` resolviendo `Silent` y el badge no, la que dejaba una
/// tarjeta bloqueada anunciandose como "· session open".
///
/// La EXISTENCIA se decide por id contra el registro, nunca por la marca del
/// titulo: la marca dice que hace la sesion, no si esta. Es la cuarta vez en
/// este goal que confundir las dos cosas cuesta un fallo.
/// `None` NO entra, y esta es la unica diferencia con `continuous_here`: ahi el
/// pane muerto da igual porque el modo se apagara solo, pero aqui la tarjeta
/// tiene algo mejor que decir. Un pane que ya no existe no puede necesitar nada
/// de nadie; lo que hace falta es la pista de `s` para re-arrancarlo, y taparla
/// con `⚑ needs you` mandaria al usuario a un pane que no esta.
fn blocked_here(app: &App, key: &str) -> bool {
    match app.pane_for_story(key) {
        StoryPane::Marked(p) => app.store.is_blocked(&p.id),
        StoryPane::Silent => match &app.source {
            Source::Jira(j) => j
                .assignments
                .for_story(key)
                .is_some_and(|a| app.store.is_blocked(&a.pane_id)),
            Source::Tmux => false,
        },
        StoryPane::None => false,
    }
}

/// Si la story ya tiene Pull Request abierto.
///
/// NO tiene la forma de `continuous_here` ni la de `blocked_here`, y la
/// diferencia es DELIBERADA: aquellas preguntan por el pane —el modo continuous y
/// el aviso de bloqueo se guardan por `pane_id`, y es el pane quien recibe los
/// nudges—, mientras que esta pregunta por la STORY, que es de quien es el Pull
/// Request. Va directa al store, sin pasar por el registro de asignaciones.
///
/// Es lo que hace que la marca sobreviva al pane. Mientras se resolvia como las
/// otras dos, cruzando `for_story` con `is_published(pane_id)`, moria con el pane
/// — y el pane cerrado es JUSTO el caso mas frecuente de una story publicada,
/// porque la sesion termino su trabajo. Un rastro que desaparece en su caso normal
/// no es un rastro durable de nada. El mismo defecto se llevaba por delante el
/// polling entero (ver `App::stories_awaiting_review`): es la clase, no la
/// instancia.
fn published_here(app: &App, key: &str) -> bool {
    match &app.source {
        Source::Jira(_) => app.store.is_published(key),
        Source::Tmux => false,
    }
}

/// "1 project" / "3 projects". Mismo criterio que el "1 story" de
/// `--jira-check`: un plural mal puesto resta credibilidad a lo demas.
pub fn projects(n: usize) -> String {
    if n == 1 {
        "1 project".to_string()
    } else {
        format!("{} projects", n)
    }
}

/// LA CABEZA QUE COMPARTEN LAS DOS BARRAS.
///
/// `?` y `q` son las teclas de DESCUBRIMIENTO y de SALIDA: sin la primera no se
/// llega a ninguna otra —el repertorio completo vive en la ayuda— y sin la
/// segunda el usuario no sabe irse. Van LAS PRIMERAS porque la barra CORTA por
/// la derecha sin marca, asi que el orden decide que se pierde.
///
/// MEDIDO antes de moverlas, dibujando a 80 columnas con el estado mas corto
/// (`ready`, que deja 69 columnas para las teclas):
///
/// ```text
///  ready  [←→↑↓] nav  [J/K] move swimlane  [1-9] assign  [n]ew [e]dit [d]el  [y]
///  ready  [←→↑↓] nav  [s]tart  [m]erge  [w]orktree  [c]ont  [r]eload  [?] help
/// ```
///
/// O sea que en tmux se perdian `[?]` y `[q]` con el estado mas corto posible, y
/// en Jira se perdia `[q]uit`. Con un estado realista de continuous —que deja 32
/// columnas— se perdia todo salvo la navegacion.
///
/// `concat!` solo acepta literales, asi que las dos barras la repiten en su
/// propio literal y un test ata que las DOS empiezan por ella. Es la forma de
/// que el arreglo no decaiga en una sola barra: el defecto es de la CLASE —las
/// dos barras cortaban justo estas dos teclas— y cerrarlo en una sola lo
/// repetiria dentro del mismo ciclo que lo denuncia.
#[cfg(test)]
const BAR_HEAD: &str = "[?] help  [q]uit  ";

/// Teclas del tablero de tmux, con `BAR_HEAD` delante. El orden de detras es por
/// FRECUENCIA: navegar y saltar al pane es lo que se hace a cada rato; renombrar
/// una swimlane o refrescar a mano, casi nunca. Lo del final es lo que se puede
/// perder sin dejar al usuario encerrado, y todo ello esta en `TMUX_HELP`.
const TMUX_BOARD_KEYS: &str = concat!(
    "[?] help  [q]uit  ",
    "[←→↑↓] nav  [enter] jump  [s] send  [c]ont  [n]ew [e]dit [d]el  \
     [y] copy  [1-9] lane  [J/K] swimlane  [R] rename  [r]efresh"
);

/// Teclas del tablero de Jira, con `BAR_HEAD` delante y el mismo criterio. `w`
/// va la ultima de las acciones: es la unica destructiva y la menos frecuente
/// —solo despues de mergear—, asi que es la que puede cederle el sitio a las
/// demas cuando el estado se come el presupuesto.
///
/// `p` y `v` van JUSTO ANTES que `w` y no entre las frecuentes: como `w`, solo
/// tienen sentido despues de mergear, asi que son de las primeras que pueden
/// cederle el sitio. Y como todas las que la barra descarta, estan documentadas en
/// la ayuda —lo ata `every_key_the_bars_drop_is_in_the_help`—: la barra RECUERDA y
/// la ayuda REFERENCIA.
///
/// `v` va DETRAS de `p` porque es el paso siguiente del recorrido: se prepara el
/// despliegue, se despliega, y despues se comprueba. El orden de la barra sigue el
/// orden en que el usuario los necesita.
const JIRA_BOARD_KEYS: &str = concat!(
    "[?] help  [q]uit  ",
    "[←→↑↓] nav  [s]tart  [p]ublish  [m]erge  [c]ont  [r]eload  [d]eploy  [v]erify  [w]orktree"
);

fn draw_status(f: &mut Frame, area: Rect, app: &App) {
    // En Jira solo se anuncian las teclas que hacen algo. Prometer [n]ew o
    // [e]dit ahi seria decirle al usuario que puede hacer cosas que no puede.
    //
    // LA BARRA ES DESCUBRIMIENTO, NO CATALOGO. Detras de `BAR_HEAD` van las
    // frecuentes y al final las prescindibles, porque lo que no quepa se
    // descarta POR EL FINAL. Ninguna tecla cambia de significado ni deja de
    // funcionar: cambia QUE se anuncia y EN QUE ORDEN.
    let keys: &str = match (&app.mode, &app.source) {
        // `r` (refresh) cierra la fila y antes ni se anunciaba; la posicion es la
        // suya justamente porque el tablero se refresca solo cada pocos segundos.
        (Mode::Board, Source::Tmux) => TMUX_BOARD_KEYS,
        (Mode::Board, Source::Jira(_)) => JIRA_BOARD_KEYS,
        // LA CONFIRMACION DEL MERGE TIENE SU PROPIA LINEA, y no el `[esc] cancel`
        // generico. Con aquel, la barra y el cuadro decian cosas distintas del
        // mismo momento: el cuadro nombra la tecla que acepta y la barra anunciaba
        // SOLO `esc`, o sea que escondia la unica que importa aqui y presentaba
        // como unica salida una de las muchas que cancelan. Dos textos del mismo
        // binario no pueden contradecirse sobre el mismo flujo.
        //
        // Y por eso es LA MISMA CONSTANTE que pinta el cuadro (`MERGE_CONFIRM_KEYS`)
        // y no un literal igual escrito aparte: con dos literales, cambiar la tecla
        // en un sitio dejaba al otro anunciando la vieja.
        (Mode::MergeConfirm(_), _) => MERGE_CONFIRM_KEYS,
        // La confirmacion de PUBLICAR, con su propia constante por lo mismo que las
        // demas: la que pinta el cuadro y la que anuncia la barra son UNA.
        (Mode::PublishConfirm(_), _) => PUBLISH_CONFIRM_KEYS,
        // LA CONFIRMACION DE LA LIMPIEZA TIENE SU PROPIA LINEA, por lo mismo que
        // la del merge: con el `[esc] cancel` generico, la barra escondia la unica
        // tecla que importa aqui. Y es LA MISMA CONSTANTE que pinta el cuadro.
        //
        // Salvo cuando el cuadro se NIEGA: ahi no hay tecla que aceptar, y
        // anunciarla seria prometer una accion que no va a ocurrir.
        (Mode::CleanupConfirm(c), _) => {
            if matches!(c.changes, Some(0)) {
                CLEANUP_CONFIRM_KEYS
            } else {
                "any key closes"
            }
        }
        // LA CONFIRMACION DE LA PREPARACION TIENE SU PROPIA LINEA, por lo mismo que
        // las otras dos, y con LA MISMA CONSTANTE que pinta el cuadro: con dos
        // literales iguales escritos aparte, cambiar la tecla en un sitio dejaba al
        // otro anunciando la vieja.
        (Mode::PrepareConfirm(_), _) => PREPARE_CONFIRM_KEYS,
        // LA CONFIRMACION DE LA COMPROBACION, por lo mismo que las otras tres y con
        // LA MISMA CONSTANTE que pinta el cuadro.
        (Mode::ProdCheckConfirm(_), _) => PROD_CHECK_CONFIRM_KEYS,
        _ => "[esc] cancel",
    };
    let line = Line::from(vec![
        Span::styled(
            format!(" {} ", app.status),
            Style::default().fg(Color::Black).bg(Color::Cyan),
        ),
        Span::styled(format!(" {}", keys), Style::default().fg(DIM)),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

// ---- overlays ----

/// Ayuda del tablero de Jira. Explica lo unico que no se deduce mirando: por
/// que una columna agrupa varios estados y por que no esta el trabajo cerrado.
const JIRA_HELP: &str = "\
 JIRA BOARD

   One swimlane per Jira project from your [[mapping]]
   blocks, one card per story.

 NAVIGATE
   ←  →        move between cards; at the edge of a section
               it switches column (TODO / IN PROGRESS / WAITING)
   ↑  ↓        move up/down within the card column
   Enter       jump to the session working on it
   s           start the selected story
   p           publish it: push branch, open PR (asks first)
   m           merge its pull request (asks first)
   d           prepare its deployment once merged (asks first)
   v           check it in production, read only (asks first)
   w           remove its worktree once merged (asks first)
   c           keep its session going (continuous mode)
   r           reload the stories from Jira
   ?           open this page
   q           quit

   This page is longer than the box: j / k scroll it, and
   the indicator at the bottom right says where you are.

 START A STORY
   s asks first, showing the worktree path, the branch and
   the target state. Only y starts it; any other key cancels
   and nothing is created.

   Three things then happen, in this order:
     1. a worktree next to the repo, on branch feat/<key>
     2. a tmux pane with a Claude session inside it
     3. the card moves to the in-progress state

   A card in progress marked 'no pane' is normal, not a
   bug: it moves in step 3 because the pane opened, so if
   the session inside it does not survive (you declined
   Claude's trust prompt, or closed the pane) the card
   stays in progress with nothing running. Press s on it
   to open a new session: it is already in progress, so
   the card is not moved again. The card says so itself,
   so you do not need this page to get out of it.

   The order is not arbitrary: a worktree can be removed and
   a pane killed, but a Jira transition leaves a permanent
   entry in the card history, so it goes last. If a step
   fails, the message says what was done and what was not:
   a failed pane removes the worktree and never touches
   Jira, while a failed transition keeps both, because local
   work is still valid.

   The focus stays on the board, so you can watch the card
   move. Starting the same story twice reuses its worktree
   and its pane instead of opening a second one.

 CONTINUOUS MODE
   c turns it on for the session behind the selected card,
   marked ⟳ on the card. While it is on, every time that
   session stops and waits, ckan types 'continua' + Enter
   for it, so the story moves on unattended. c again turns
   it off; it asks nothing first, because turning it OFF
   creates nothing and touches nothing in Jira. Turning it
   back ON over a blocked card does move that card: see
   below.

   It is never on by default. Starting a story opens the
   session and stops there: ckan does not type into your
   sessions unless you ask it to, story by story.

   The session has two ways to end the mode, both by
   writing a file under state/ckan/signals/ that ckan reads
   on the next refresh. Finished: the mode goes off and the
   story is published — see PUBLISHING below.
   Blocked — it needs a credential, a decision, something
   only you can give — and then the block reaches the card:

     · the mode goes off, since 'continua' unblocks nothing
     · the card is flagged ⚑ needs you
     · the card moves to Blocked / Impediment / On Hold,
       whichever your project offers
     · one comment is written on it, prefixed 'ckan · ',
       saying what the session needs

   Only ONE comment per block, not one per refresh. If your
   project has no blocked state the card stays where it is
   and the comment is written anyway: the message on the
   status bar says which of the two happened, so a card
   that did not move is never a silent surprise.

   Press c again once you have unblocked it. That clears the
   flag, hands back the wheel, and moves the card BACK to
   In Progress, so the board nobody reads through ckan does
   not keep a story sitting in Blocked that no longer is.
   If you already moved it yourself, ckan leaves it alone;
   if your workflow offers no way back, it says so instead
   of inventing a state.

 PUBLISHING
   Publishing is not a key: it is what happens when a
   session signals 'done'. To publish a story again from
   nothing, press s to start it (that recreates its
   worktree and its pane), let the session work, and it
   publishes itself when it finishes.

   When a session signals it is done, ckan closes the story
   for you, in this order:

     1. git push of the worktree branch
     2. gh pr create, ready for review and NOT a draft:
        a draft cannot be approved
     3. the card moves to In Review / Review / Code Review,
        whichever your project offers
     4. one comment on the card with the pull request URL

   The pull request is titled '<KEY>: <story summary>' and
   its body is the link to the story and nothing else: the
   description already travels with the session, and a copy
   would drift the moment somebody edits it in Jira.

   ckan NEVER COMMITS FOR YOU. If the worktree has
   uncommitted changes it says so and stops: nothing is
   pushed and the card is not moved. Commit in that session
   and signal done again.

   If the pull request cannot be created, the card is NOT
   moved either — a card in In Review with no pull request
   sends the team to review something that is not there. The
   message says what was done and what was not.

   If your project has no review state the pull request is
   created anyway and the comment is written; you get told
   the card stayed put. No state is ever invented.

   Signalling done twice does not open a second pull
   request: ckan asks first and reuses the one that is
   already there.

   The base branch is the one your remote calls its default,
   asked repo by repo. It is not assumed to be main.

   All of this needs gh installed and logged in. ckan checks
   at startup and warns then, not when you have just
   finished a story.

 COLUMNS
   The headers are generic on purpose. A column groups
   several Jira states, and each project has its own
   workflow, so one row of headers cannot name them all.
   The REAL state of each story is on its card, in
   brackets: RM-9 [In Review].

   TODO         To Do, Backlog, Open, New, and any state
                this board does not know about — a story is
                never dropped, only placed in TODO
   IN PROGRESS  In Progress, In Dev, In Development
   WAITING      Blocked, In Review, Review, Waiting — the
                work is stopped waiting for someone, the
                same thing WAITING already means in the
                session board

   Stories in a done state are not shown: this is a board
   of live work, not the whole history of the project.

 CARDS
   Each card shows the story key, its real Jira state and
   the state of the pane working on it (working / waiting
   for you / needs you), with ⟳ in front when continuous
   mode is on for that session. 'no pane yet' means no
   session is on that story — press s to open one. On a
   card already in progress the same case reads
   'no pane · s restarts' in yellow, because there it is
   not the normal start but a session that went away.

   A card whose story was published reads ⇧ PR open, and
   keeps saying it after the pane is gone: the status bar
   is overwritten on the next refresh, so the card is the
   only lasting trace that the pull request exists. It says
   'PR open' and not 'in review' because what is certain is
   the pull request; the card may have failed to move.
   Pressing c on that session clears the mark.

   Once a reviewer submits, that mark is replaced by what
   they said: ⚑ review changes when they asked for changes,
   ⇧ approved when they approved. 'review changes' carries
   the same ⚑ as 'needs you' because it means the same to
   you — something is waiting on you. 'approved' says
   approved and not 'ready to merge': what is certain is
   that one reviewer approved, not that the merge can
   happen — pressing m is what finds that out.

   Once the pull request is merged the card reads ⇧ merged,
   which replaces all of the above: nothing else can happen
   to that pull request. It keeps the ⇧ and not the ⚑
   because it asks nothing of you.

   The review marks outlive the pane, which usually
   closes right after publishing — and so does the polling
   itself, so a review that lands after you closed the pane
   still reaches the card. Starting the story again with s,
   or pressing c on a live session, clears the marks and
   stops the polling; publishing again replaces them with
   the pull request you just opened. The one exception is a
   story whose polling already stopped: there s keeps the
   pull request AND the review it already read, and puts the
   polling back, because nothing is going to replace that PR
   — only a directory was missing, so nothing that was true
   about the review stopped being true. The confirmation
   says which of the two you are about to do before you
   accept.

   The WORKTREE is the one thing the polling cannot do
   without: gh is asked from inside it. Remove it — or
   empty it, which is the same to git — and the card reads
   ⚑ polling stopped, ckan stops asking, and it says so
   once in the bar. That is deliberate: asking from a
   directory that is not there would be one failed gh per
   minute, in silence, for ever.

   Put the worktree back and the polling RESUMES ON ITS
   OWN: every cycle looks at the disk again, so the mark
   clears itself and no key is needed. Pressing s also
   works and rebuilds the worktree for you, but it opens a
   new session, which is more than you asked for if all you
   wanted was the polling back. A network failure is the
   opposite case and is never announced: it retries on its
   own next cycle.

   The pane of a story is looked up in the registry ckan
   writes when it opens it, so it is exact. For panes you
   opened yourself, it falls back to matching the story key
   in the window name or the pane title.

 REVIEWS
   ckan reads the reviews of every published story once a
   minute, on its own clock and not with the 2s board
   refresh: each cycle runs one gh per story. Only stories
   with a pull request are asked about.

   Nothing happens until the reviewer SUBMITS the review. A
   comment still in progress is not a submitted review and
   never triggers work.

     changes requested  the card goes back to In Progress /
                        In Dev, whichever your project has,
                        and ckan writes ONE comment with a
                        link to the pull request
     approved           shown on the card, nothing written
                        to Jira: being approved does not
                        change what you have to do yet.
                        Press m to merge it — see MERGING
     commented          seen and nothing else

   The comment carries the LINK and not the review text: a
   copy would drift the moment the reviewer edits theirs.

   The same review never acts twice: ckan remembers how far
   it read, per story. And if the read fails the card is not
   moved — it tries again next cycle.

 MERGING
   m merges the pull request of the selected story. It is
   the one thing ckan does that CANNOT BE UNDONE, so it is
   the one thing the polling never does on its own: you
   press the key, and the box asks first showing the branch
   it merges, the worktree it runs from and where the card
   goes. Only y confirms; any other key cancels.

   The box is NOT accepted with m, the key that opened it,
   and that is on purpose: two m in a row — a stuck key,
   fast typing — would merge with nothing drawn in between.
   y is the same key that confirms starting a story.

   m is offered on a card that reads ⇧ approved. On any
   other one it says what is missing instead of doing
   nothing.

   ckan asks GitHub what happened to the pull request before
   merging, and the answer decides:

     open, mergeable  it merges, the card moves to Done /
                      Closed / Resolved, whichever your
                      project offers, and ONE comment is
                      written on it
     already merged   it does NOT merge again — the card
                      still moves and the message says it
                      was already merged, not that ckan did
     closed           nothing is merged and the card is NOT
                      moved: that work was dropped, and
                      moving it would claim it shipped
     not mergeable    nothing happens, and the reason is
                      named: conflicts, checks still
                      running, or the base branch blocking

   No merge strategy is passed: squash or rebase is your
   repo's policy, not ckan's.

   The merge is never retried on its own. If gh is cut off
   mid-merge the message says the merge MAY have gone
   through and sends you to GitHub, because pressing m again
   blind could merge twice. That one does not live in the
   status bar only: the card is flagged ⚑ merge unconfirmed
   and stays flagged until a merge that DOES land, because
   the bar is overwritten by the next review cycle and this
   is the one thing you cannot afford to miss.

   The card then reads ⇧ merged, which replaces every other
   pull request mark, AND IT STAYS ON THE BOARD until you
   press r. It does not vanish the moment it lands: a card
   disappearing is what happens when something goes wrong,
   and this is the one irreversible thing ckan does — you
   get to see what happened to it. The next r drops it,
   because by then Jira reports the story as finished and
   this board only shows live work.

   MERGING LEAVES THE WORKTREE AND THE BRANCH ALONE. Nothing
   on your disk is touched by m. Removing them is a separate
   key you press yourself — see CLEANING UP below.

 PREPARING A DEPLOYMENT
   p PREPARES the deployment of a merged story. It does NOT
   deploy: read that twice, because it is the whole point.
   ckan never talks to Jenkins — no build, no branch scan,
   no request of any kind. Your Jenkins is shared, and a
   build at the wrong time is noticed.

   What p actually does, after you confirm with y:
     1. writes a prompt file under your state directory
     2. opens a tmux pane with a Claude session in it
     3. hands that session the PATH of the prompt

   That is all. The session reads the prompt, works out how
   the repo is deployed with the jenkins skill, and then
   WAITS. You are the one who fires the deployment, in that
   pane, when you want to.

   The box shows the path of the prompt on its own line
   before you accept. Read it: it is where what the session
   will do gets written, and it is your way in if the pane
   never opens. It carries the story key, the branch, the
   pull request URL and the repo.

   IF THE PULL REQUEST URL IS NOT ON RECORD the box and the
   prompt both SAY SO, and neither makes one up. Stories
   published by an older ckan have no URL stored anywhere,
   and a guessed link would send you to the wrong pull
   request right before a deployment. The other three go in
   as usual.

   The prompt lives NEXT TO ckan's own state and not in the
   worktree, on purpose: w deletes the worktree, and the
   normal order is merge, clean up, then deploy — a prompt
   in there would be gone exactly when you need it.

   The card then reads ⚑ ready to deploy. It carries the ⚑
   of 'needs you' because that is what it means: the session
   is sitting there waiting on you. It names what is still
   PENDING and never says deployed, because ckan does not
   deploy — YOU fire it, from that pane. That mark is not a
   stored flag — ckan looks at the disk and at the pane
   every time it draws, so it disappears by itself when you
   close the pane or delete the prompt.

   p on a story that is not merged offers nothing and says
   so. Pressing it twice reuses the same pane and rewrites
   the same file: no second session, no second prompt.

 CHECKING PRODUCTION
   v opens a READ ONLY check of a merged story in
   production. It is the last step of the trip: start,
   publish, review, merge, clean up, prepare the deploy,
   deploy it yourself — and then look.

   CKAN NEVER TOUCHES PRODUCTION. Not one request, not even
   to look. It writes a prompt file, opens a tmux pane and
   writes one comment on the Jira card. That is the whole
   list. The only thing ckan talks to over the network in
   this flow is Jira, the same as everywhere else.

   The session in that pane is the one that looks, and its
   prompt tells it in the first line to read and never
   write: no POST, no login with real credentials, no form,
   no command that changes data, no deploy, no rollback.

   Read that distinction once, because it matters: ckan not
   touching production is STRUCTURAL — there is no code in
   it that could. The session obeying the read-only rule is
   an INSTRUCTION to a Claude, which is a much weaker thing.
   ckan does not promise the second one.

   WHERE PRODUCTION IS comes from prod_url in that project's
   [[mapping]] block, next to jira_project and repo. It is
   OPTIONAL and no existing config has it, so if it is
   missing the box and the prompt both SAY SO and name the
   key to add — neither invents one. A guessed URL would
   send the session to look at somebody else's site and call
   your production fine.

   The box shows what you are about to open: where
   production is, which branch got deployed, the repo, and
   the path of the prompt on its own line. Only y opens it.

   The card then reads ⚑ checking prod, a gerund on purpose:
   it means a session is looking RIGHT NOW, not that
   anything was verified or found correct. Nobody has said
   that yet — you say it, after reading what the session
   reports. Like the deploy mark it is not a stored flag:
   ckan looks at the disk and at the pane every time it
   draws.

   v and p do not share a pane. Preparing the deploy and
   checking production on the same story give you two
   separate sessions, and pressing each key again reuses its
   own — the check never overwrites the deployment sitting
   next to it.

   ONE COMMENT is written on the Jira card saying the check
   was opened, so the trail does not depend on anyone
   reading a prompt. It says opened, not passed.

 CLEANING UP
   w removes the worktree of the selected story and its
   LOCAL branch, once its pull request is merged. It is the
   only key that deletes anything from your disk, so it is
   never automatic: you press it, and the box asks first.

   The box shows the two things you cannot guess: the EXACT
   path it would remove, and HOW MANY uncommitted changes
   are inside it — the number, not 'some'. Read the path: it
   is what tells you whether ckan is pointing where you
   think. Only y removes; any other key cancels.

   IF THERE IS UNCOMMITTED WORK INSIDE, ckan REFUSES, and y
   does not override it. That is not a stronger warning, it
   is a no: confirming protects you from a slip, it cannot
   protect you from not knowing what is in there. Commit it
   in that worktree, or remove the directory by hand if you
   really mean to drop it. ckan will not be the one that
   destroys your work.

   Two safety nets are git's own and ckan keeps them:
   the worktree is removed WITHOUT --force, so git refuses
   on its own if anything is uncommitted, and the branch is
   deleted with -d and never -D, so git refuses if it is not
   merged. If the branch is kept, the bar says why.

   THE REMOTE BRANCH IS NEVER TOUCHED. The local one is one
   command away from being recreated; the remote one you
   share with other people, and GitHub already offers to
   delete it when the pull request is merged.

   w on a story that is not merged offers nothing and says
   so. Pressing it twice is safe: the second time it says
   the worktree is already gone, and nothing fails.

 NOTES
   The board is loaded once at start and whenever you press
   r; it does not poll Jira in the background. What ckan
   does poll is GitHub, for the reviews above.

   A project that fails to load keeps its swimlane, with
   the reason on its bottom border, so one broken project
   does not hide the rest.";

fn centered(area: Rect, pw: u16, ph: u16) -> Rect {
    let v = Layout::vertical([
        Constraint::Percentage((100 - ph) / 2),
        Constraint::Percentage(ph),
        Constraint::Percentage((100 - ph) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - pw) / 2),
        Constraint::Percentage(pw),
        Constraint::Percentage((100 - pw) / 2),
    ])
    .split(v[1])[1]
}

fn draw_prompt_editor(f: &mut Frame, area: Rect, editing: bool, buf: &str) {
    let a = centered(area, 80, 70);
    f.render_widget(Clear, a);
    let title = if editing {
        " edit prompt "
    } else {
        " new prompt "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            title,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " [ctrl-s] save · [esc] cancel · [enter] new line ",
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let text = format!("{}█", buf);
    f.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: false }),
        inner,
    );
}

fn draw_note_editor(f: &mut Frame, area: Rect, doing: &str, next: &str, field: usize) {
    let a = centered(area, 70, 40);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Green))
        .title(Span::styled(
            " pane note ",
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " [tab] switch field · [ctrl-s] save · [esc] cancel ",
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Min(0),
    ])
    .split(inner);

    let lbl = |s: &'static str, on: bool| {
        Paragraph::new(s).style(if on {
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FAINT)
        })
    };
    f.render_widget(lbl("▸ what I am doing", field == 0), rows[0]);
    f.render_widget(
        Paragraph::new(if field == 0 {
            format!("{}█", doing)
        } else {
            doing.to_string()
        })
        .wrap(Wrap { trim: false }),
        rows[1],
    );
    f.render_widget(lbl("↳ what I expect next", field == 1), rows[2]);
    f.render_widget(
        Paragraph::new(if field == 1 {
            format!("{}█", next)
        } else {
            next.to_string()
        })
        .wrap(Wrap { trim: false }),
        rows[3],
    );
}

fn draw_rename(f: &mut Frame, area: Rect, lane: usize, buf: &str, app: &App) {
    let a = centered(area, 50, 20);
    f.render_widget(Clear, a);
    let color = LANE_COLORS[lane];
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(color))
        .title(Span::styled(
            format!(" rename swimlane {} ", app.store.position_of(lane) + 1),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " [enter] save · [esc] cancel ",
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);
    f.render_widget(Paragraph::new(format!("{}█", buf)), inner);
}

fn draw_send(f: &mut Frame, area: Rect, targets: &[(String, String)], sel: usize) {
    let a = centered(area, 75, 60);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            " Send to which pane? ",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " [↑↓] choose · [enter] type and jump · [esc] cancel ",
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let rows = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).split(inner);
    f.render_widget(
        Paragraph::new(Text::from(vec![
            Line::from(vec![
                Span::styled("▸ ", Style::default().fg(TEXT)),
                Span::styled(
                    "= same swimlane as the prompt",
                    Style::default().fg(DIM),
                ),
            ]),
            Line::from(Span::styled(
                "The text is typed into the pane and you jump there — review it, then press Enter.",
                Style::default().fg(DIM),
            )),
        ])),
        rows[0],
    );

    // Los de la lane del prompt vienen marcados con "▸" y ordenados primero.
    let items: Vec<ListItem> = targets
        .iter()
        .enumerate()
        .map(|(i, (_, label))| {
            let same_lane = label.starts_with('▸');
            let st = if i == sel {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if same_lane {
                Style::default().fg(TEXT)
            } else {
                Style::default().fg(FAINT)
            };
            ListItem::new(format!(" {} ", label)).style(st)
        })
        .collect();
    f.render_widget(List::new(items), rows[1]);
}

/// Lo que la etiqueta ocupa antes del valor. 13 y no 10: "description" son 11
/// caracteres, y con 10 el valor se pegaria a la etiqueta sin separacion,
/// rompiendo la columna que forman las demas. 13 deja dos espacios incluso tras
/// la etiqueta mas larga.
const CONFIRM_LABEL: usize = 13;

/// Alto del cuadro de confirmacion, en porcentaje del area.
///
/// 70 y no el 55 que tenia: a 80x24 el 55 daba 11 filas de contenido y el peor
/// caso REAL —descripcion larga, tres adjuntos con uno no-imagen, ruta larga y
/// rama distinta— necesita 12. Con 11 el desbordamiento se comia LA FILA DEL
/// PULL REQUEST, que se anade la penultima: MEDIDO, `pull request` no aparecia
/// ni una vez en la pantalla de ese caso. Ver `confirm_lines`.
const CONFIRM_HEIGHT: u16 = 70;

/// Lo que un valor de longitud libre puede ocupar en el cuadro A 80 COLUMNAS.
///
/// Sale del ancho interior del cuadro a 80 columnas —el `centered(area, 78, ..)`
/// deja 60 de interior— menos la etiqueta. Es un tope y no un `wrap`: ver
/// `clip_value`.
///
/// SOLO PARA LAS MEDIDAS del minimo declarado, y por eso va detras de
/// `cfg(test)`: el presupuesto que el dibujado usa de verdad sale de
/// `confirm_value_for`, porque el ancho real es un PORCENTAJE y una constante
/// calculada para un tamano concreto miente en los demas. Dejarla visible en
/// produccion invitaria a volver a recortar contra ella, que es el defecto M3.
#[cfg(test)]
const CONFIRM_VALUE: usize = 60 - CONFIRM_LABEL;

/// El presupuesto de recorte que toca al ancho de interior QUE HAY.
///
/// # El defecto que cierra (M3)
///
/// `CONFIRM_VALUE` esta calculado para 80 columnas, pero el ancho del cuadro es un
/// PORCENTAJE (`centered(area, 78, ..)`): por debajo de 80 el interior es MENOR y
/// `clip_value` creia que todo cabia, asi que no marcaba nada y ratatui cortaba
/// por el borde. MEDIDO a 60 columnas, con el peor caso real:
///
///   ║pull request stays open on GitHub, ckan stop║
///   ║A Claude session opens in that worktree. Foc║
///
/// Cortes gramaticalmente incompletos y SIN MARCA — un descarte silencioso, y en
/// el eje horizontal. En el eje VERTICAL ya se habia decidido avisar por debajo
/// del minimo ("por si aun asi no cupiera"); la asimetria no estaba justificada,
/// asi que se aplica el mismo criterio a los dos ejes.
///
/// Un `saturating_sub` y no un `-`: un interior mas estrecho que la etiqueta daria
/// cero, que es un presupuesto degradado pero no un panico.
fn confirm_value_for(inner_width: u16) -> usize {
    (inner_width as usize).saturating_sub(CONFIRM_LABEL)
}

/// Cuantos adjuntos descartados se nombran UNO A UNO antes de agruparlos.
///
/// # El defecto que cierra
///
/// `skipped` era la UNICA poblacion del cuadro SIN COTA SUPERIOR: crece con los
/// adjuntos de la story, y `MAX_IMAGES` solo limita las que SI se bajan. El aviso
/// del Pull Request era la PENULTIMA fila, o sea lo primero que se caia. MEDIDO a
/// 80x24 antes de esto:
///
///   pdfs=4 -> el aviso se ve
///   pdfs=5 -> el aviso se ve, con sobrante anunciado
///   pdfs=6 -> EL AVISO SE HA IDO
///
/// Y por la otra puerta lo mismo: 14 capturas legitimas dan 4 filas `skipped: …
/// over the limit` y el mismo resultado.
///
/// # Por que las dos mitades
///
/// **Se mueven detras del aviso** porque el orden de sacrificio estaba AL REVES
/// del que la doc de `clip_value` declara: cedia el unico efecto IRREVERSIBLE y
/// sobrevivia el contenido mas REDUNDANTE del cuadro —seis filas que dicen
/// literalmente lo mismo cambiando el nombre—. Si un dato irreversible compite
/// con contenido repetido, cede el repetido.
///
/// **Y ademas se agrupan**, porque mover solo cambia a quien le toca caerse: con
/// 40 adjuntos el cuadro seguiria pidiendo 40 filas y lo que se perderia seria la
/// frase de cierre y las propias filas, en silencio salvo por el contador del
/// sobrante. Con la cota, el cuadro tiene ALTO ACOTADO pase lo que pase.
///
/// TRES y no otro numero: es lo que `confirm_worst_case` tenia por ser el caso
/// corriente —una story de Jira con un PDF de requisitos y un par de capturas— y
/// lo que cabe dejando el aviso, la frase de cierre y margen a 80x24. Por encima
/// de tres, el nombre de cada fichero deja de ser lo que el usuario necesita: lo
/// que necesita es saber CUANTOS no va a ver.
///
/// MEDIDO en `the_pull_request_warning_survives_any_number_of_attachments`, que
/// barre `n` en vez de fijarlo.
const SKIPPED_ROWS: usize = 3;

/// "1 attachment" / "2 attachments" para la fila agrupada. Por lo mismo que
/// `plural_rows` y `orchestrator::images`: una `s` de mas queda descuidada.
fn plural_attachments(n: usize) -> &'static str {
    if n == 1 {
        "attachment"
    } else {
        "attachments"
    }
}

/// Recorta un valor de longitud libre a UNA fila, marcando el recorte con `…`.
///
/// # Por que recortar y no dejar que haga wrap
///
/// Porque el alto del cuadro es finito y el `Paragraph` no tiene scroll: lo que
/// no cabe DESAPARECE SIN MARCA, y lo primero en caerse es lo ultimo que se
/// anade — que es justo la fila del Pull Request, el unico efecto irreversible
/// del comando. Con wrap, cada valor largo se comia una fila entera de mas: la
/// ruta del worktree, el summary de la story y la lista de estados destino son
/// los tres de longitud libre, o sea tres filas que se le robaban al aviso.
///
/// La eleccion es deliberada y va en la direccion que la guia fija: lo que se
/// sacrifica —el final de una ruta, de un summary o de una lista de estados— es
/// MENOS importante que un Pull Request que se abandona en silencio. Y el
/// sacrificio SE VE: el `…` dice que hay mas, mientras que la fila que se caia
/// por abajo no dejaba ni rastro.
///
/// Se mide en COLUMNAS (`Span::width`, la misma unidad con la que ratatui pinta)
/// y no en bytes ni en caracteres: un summary con acentos o con CJK descuadraria
/// las otras dos cuentas.
fn clip_value(text: &str, budget: usize) -> String {
    if Span::raw(text).width() <= budget {
        return text.to_string();
    }
    // Se corta por el FINAL y se marca: el principio de una ruta o de un summary
    // es lo que identifica de que se trata.
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = Span::raw(c.to_string()).width();
        if used + w > budget.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// Recorta POR EL MEDIO, conservando principio Y FINAL.
///
/// # Por que existe si ya hay `clip_value`
///
/// Porque hay un dato en el que el final es tan identificativo como el principio: la
/// RAMA del cuadro del merge, que es el unico campo que ese cuadro pinta en rojo
/// porque es lo que decide sobre que cae la operacion irreversible. Cortada por el
/// final, `feat/project-1234-add-the-continuous-playback-button-v1` y su `-v2` se
/// dibujaban IDENTICAS: el usuario aceptaba sin poder distinguir cual de las dos iba
/// a mergear. El principio de una rama lo comparten todas las de la misma story; lo
/// que las separa esta al final.
///
/// No sustituye a `clip_value`: en una ruta o en un summary el principio es lo que
/// identifica de que se trata, y ahi cortar por el medio solo repartiria el dano.
/// Este recorte es para lo que se lee ENTERO o no se lee.
///
/// Se mide en COLUMNAS (`Span::width`), como `clip_value` y por lo mismo.
///
/// El reparto deja la mitad mas larga DELANTE cuando el presupuesto es impar: los
/// prefijos de rama (`feat/`, la clave de la story) son lo que da contexto, y el
/// sufijo distintivo suele ser corto.
fn clip_middle(text: &str, budget: usize) -> String {
    if Span::raw(text).width() <= budget {
        return text.to_string();
    }
    // Sin sitio ni para la marca: se cae al recorte de siempre, que al menos deja
    // el `…`. Con `budget` 0 o 1 no hay nada que repartir.
    if budget <= 2 {
        return clip_value(text, budget);
    }
    let keep = budget - 1; // la marca `…` gasta una columna
    let tail_budget = keep / 2;
    let head_budget = keep - tail_budget;
    let mut head = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = Span::raw(c.to_string()).width();
        if used + w > head_budget {
            break;
        }
        head.push(c);
        used += w;
    }
    // La cola se toma DESDE EL FINAL y se le da la vuelta: lo que identifica a la
    // rama son sus ultimas columnas.
    let mut tail_rev = String::new();
    let mut used = 0usize;
    for c in text.chars().rev() {
        let w = Span::raw(c.to_string()).width();
        if used + w > tail_budget {
            break;
        }
        tail_rev.push(c);
        used += w;
    }
    let tail: String = tail_rev.chars().rev().collect();
    format!("{}…{}", head, tail)
}

/// El mismo recorte, para que `app.rs` pueda comprobar que su copia
/// (`app::clip_cols`) coincide con esta. Solo tests: produccion no cruza esta
/// frontera —`app.rs` no depende de `ui.rs`—, y es justo por eso por lo que la
/// duplicacion necesita quedar atada. Ver `app::tests::the_two_column_clips_agree`.
#[cfg(test)]
pub(crate) fn clip_value_for_test(text: &str, budget: usize) -> String {
    clip_value(text, budget)
}

/// Confirmacion del arranque de una story.
///
/// Ensena las TRES cosas que se van a hacer con sus valores reales — la ruta del
/// worktree, la rama y el estado destino — porque son irreversibles en distinto
/// grado y el usuario no puede aceptarlas a ciegas. Sin la ruta no sabe donde le
/// van a aparecer directorios; sin el destino no sabe que le van a mover la
/// tarjeta.
///
/// # El presupuesto de ALTO, medido
///
/// El cuadro no hace scroll, asi que todo lo que se pinta tiene que CABER. El
/// peor caso real a 80x24 —descripcion larga y truncada, tres adjuntos con uno
/// no-imagen, ruta de worktree larga y rama distinta de la nominal— ocupa 11 filas
/// con los valores ya recortados, y `CONFIRM_HEIGHT` da 14: tres de margen.
///
/// Antes de esto el cuadro daba 11 filas y los valores hacian WRAP, con lo que ese
/// mismo caso pedia 16: se perdian cinco filas por abajo y con ellas la
/// descripcion, las imagenes, el `skipped:`, EL PULL REQUEST y la frase de cierre.
/// MEDIDO en la TUI real: `capture-pane | grep -c "pull request"` daba 0, y ahora
/// da 1.
///
/// Las dos mitades del arreglo hacen falta y ninguna sobra: subir el alto sin
/// recortar seguiria desbordando (16 > 14), y recortar sin subir el alto dejaria
/// el peor caso EXACTAMENTE en el borde (11 para 11), o sea que la primera fila
/// que alguien anadiera volveria a tirar el aviso fuera. El margen se mide en
/// `the_confirm_interior_is_what_the_layout_really_gives_at_80x24`, que ademas
/// cuenta las filas del propio dibujado en vez de creerse este numero.
///
/// Y por si aun asi no cupiera —una terminal MAS BAJA de 24, que ya no es el
/// minimo que soportamos— el sobrante se ANUNCIA en la ultima fila en vez de
/// desaparecer: un descarte silencioso es peor que no hacer nada.
fn draw_start_confirm(f: &mut Frame, area: Rect, s: &Start) {
    let a = centered(area, 78, CONFIRM_HEIGHT);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            format!(" Start {}? ", s.story_key),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " [y] start · any other key cancels ",
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let label =
        |t: &str| Span::styled(format!("{:<w$}", t, w = CONFIRM_LABEL), Style::default().fg(FAINT));
    // EL PRESUPUESTO SALE DEL ANCHO QUE HAY, no de la constante de 80 columnas: el
    // ancho del cuadro es un PORCENTAJE, asi que el presupuesto tambien tiene que
    // serlo. Ver `confirm_value_for`.
    let budget = confirm_value_for(inner.width);
    // Los valores de longitud libre se RECORTAN a una fila, con marca. Ver
    // `clip_value`: lo que costaba el wrap era la fila del Pull Request.
    let value = |t: String| Span::styled(clip_value(&t, budget), Style::default().fg(TEXT));

    // El estado ya de desarrollo se dice aqui y no despues: es la diferencia
    // entre mover la tarjeta y no tocarla, y el usuario tiene que saber cual de
    // las dos esta aceptando.
    let card = if crate::orchestrator::is_dev_state(&s.status) {
        format!("stays in {} (already in progress)", s.status)
    } else {
        // El destino se nombra como la lista de candidatos y no como un estado
        // concreto: el nombre del estado de desarrollo lo configura cada
        // proyecto, y prometer uno que su workflow no tenga seria ensenar en la
        // confirmacion algo que no va a pasar.
        format!("{}  →  first of: {}", s.status, s.target)
    };

    // Cuando el worktree que se reutiliza no esta en la rama de su slug, se dice
    // aqui: el usuario esta retomando un worktree que no esta donde esperaba, y
    // eso hay que saberlo ANTES de aceptar, no despues de que Claude arranque.
    //
    // El recorte se reparte entre los dos trozos y no se aplica a cada uno por su
    // cuenta: son DOS spans en la MISMA fila, asi que dos recortes de 47 columnas
    // darian una fila de 94 que volveria a hacer wrap. La rama se lleva la mitad
    // y el aviso lo que quede, porque el aviso es el que dice la anomalia.
    let mut branch_line = vec![label("branch")];
    if s.branch != s.nominal_branch {
        let warn = format!("  (existing worktree, not {})", s.nominal_branch);
        let half = budget / 2;
        let shown = clip_value(&s.branch, half);
        let left = budget.saturating_sub(Span::raw(&shown).width());
        branch_line.push(Span::styled(shown, Style::default().fg(TEXT)));
        branch_line.push(Span::styled(
            clip_value(&warn, left),
            Style::default().fg(Color::Yellow),
        ));
    } else {
        branch_line.push(value(s.branch.clone()));
    }

    // Las filas de `skipped:` se acumulan APARTE y se pintan DETRAS del aviso del
    // Pull Request. Ver `SKIPPED_ROWS`.
    let mut skipped_lines: Vec<Line> = Vec::new();

    let mut lines = vec![
        Line::from(vec![
            label("story"),
            value(format!("{}  {}", s.story_key, s.summary)),
        ]),
        Line::from(""),
        Line::from(vec![label("worktree"), value(s.worktree_path.display().to_string())]),
        Line::from(branch_line),
        Line::from(vec![label("card"), value(card)]),
    ];

    // La descripcion se cuenta en LINEAS y no en bytes ni en caracteres: es lo
    // que el usuario percibe al abrir el fichero, y es la misma unidad con la
    // que ya se cuentan las imagenes ("2 images"). El recuento sale de la MISMA
    // funcion que decide lo que se escribe, no de un `lines()` propio: prometer
    // 12 y escribir otra cosa seria aceptar una cosa y que ocurriera otra.
    //
    // Esta linea SI aparece siempre, con `none` cuando no hay descripcion, al
    // reves que la de imagenes. La diferencia no es un descuido: una story sin
    // descripcion es el caso MAS COMUN en Jira (es el estado por defecto), y es
    // justo cuando el usuario querra saber que la sesion va a arrancar sin
    // contexto escrito, mientras aun puede cancelar y rellenarla.
    //
    // Es DELIBERADAMENTE distinta de la fila `images` de mas abajo, que si se
    // omite entera cuando no hay adjuntos: no adjuntar nada es lo normal y no
    // cambia lo que la sesion va a saber, asi que anunciarlo seria ruido.
    // Igualarlas "por simetria" romperia el test que exige ver `description
    // none`. Si se cambia una, hay que decidir la otra a proposito.
    let desc = match crate::orchestrator::preview_description(&s.description) {
        Some(n) => {
            let mut t = crate::orchestrator::lines(n);
            if s.description_truncated {
                // Un recorte se dice ANTES de aceptar: lo que la sesion va a
                // leer no es la descripcion entera.
                t.push_str(" (truncated)");
            }
            t
        }
        None => "none".to_string(),
    };
    lines.push(Line::from(vec![label("description"), value(desc)]));

    // El recuento de imagenes sale de lo que la carga YA trajo: pulsar `s` no
    // hace ninguna peticion, y meter red en este camino convertiria en una
    // espera lo que hoy es instantaneo. Puede quedarse viejo si alguien adjunta
    // algo tras el ultimo refresco, y esta bien: la confirmacion no miente sobre
    // lo que ckan va a hacer, dice lo que ckan SABE. Para lo demas esta `r`.
    //
    // La linea solo aparece cuando hay adjuntos: una story sin ellos tiene que
    // ver exactamente el mismo cuadro que antes de que esto existiera.
    if !s.attachments.is_empty() {
        // El recuento sale de la MISMA funcion que ejecuta la descarga, no de un
        // "cuantos son imagen": si una pasa de tamano o sobra por cupo, aqui
        // tiene que verse ya. Prometer 6 y bajar 5 seria aceptar una cosa y que
        // ocurriera otra.
        let (n, skipped) = crate::orchestrator::preview_attachments(&s.attachments);
        lines.push(Line::from(vec![
            label("images"),
            value(if n == 0 {
                "none will be downloaded".to_string()
            } else {
                format!("{} downloaded into the worktree", crate::orchestrator::images(n))
            }),
        ]));
        // Lo que NO se va a bajar se dice ANTES de aceptar y no solo despues: el
        // usuario que adjunto un PDF, o una captura de 12 MB, tiene que saber que
        // la sesion no la vera mientras aun puede cancelar.
        //
        // Tambien recortado a una fila: el motivo lleva el NOMBRE DEL FICHERO, que
        // es de longitud libre, y un PDF de requisitos con nombre largo gastaba dos
        // filas — el caso mas normal que hay, y el que tiraba el aviso del PR fuera
        // del cuadro.
        //
        // NO SE PINTAN AQUI: se guardan y se emiten DETRAS del aviso del Pull
        // Request. Ver `SKIPPED_ROWS`.
        for reason in skipped.iter().take(SKIPPED_ROWS) {
            skipped_lines.push(Line::from(vec![
                label(""),
                Span::styled(
                    clip_value(&format!("skipped: {}", reason), budget),
                    Style::default().fg(Color::Yellow),
                ),
            ]));
        }
        // EL RESTO, AGRUPADO EN UNA FILA. Es lo que le pone COTA a la unica
        // poblacion del cuadro que no la tenia: `skipped` crece con los adjuntos de
        // la story y `MAX_IMAGES` solo limita las que SI se bajan. Sin esto, 40
        // adjuntos son 40 filas y no hay alto que aguante.
        //
        // Se agrupa el SOBRANTE y no todas: los primeros motivos llevan el nombre
        // del fichero, que es lo que permite saber CUAL no va a ver la sesion, y
        // cambiar eso por un recuento perderia el dato en el caso corriente —una
        // story con uno o dos PDFs—, que es justo donde si cabe. Lo que se pierde
        // es la cola, que es el contenido mas REDUNDANTE del cuadro: las filas
        // dicen literalmente lo mismo cambiando el nombre.
        if skipped.len() > SKIPPED_ROWS {
            let more = skipped.len() - SKIPPED_ROWS;
            skipped_lines.push(Line::from(vec![
                label(""),
                Span::styled(
                    clip_value(
                        &format!(
                            "skipped: {} more {} not downloaded",
                            more,
                            plural_attachments(more)
                        ),
                        budget,
                    ),
                    Style::default().fg(Color::Yellow),
                ),
            ]));
        }
    }

    // EL PULL REQUEST, cuando lo hay. Es el efecto de mayor consecuencia del
    // comando —soltar un PR abierto y dejar de vigilarlo— y era el unico que
    // pasaba en silencio, mientras el cuadro si avisaba de matices menores como
    // `(existing worktree, not feat/rm-9)` o `description none`. El caso que lo
    // hace frecuente: varias tarjetas, panes cerrados, el usuario no recuerda cual
    // estaba parada y la ayuda le acaba de decir que `s` arregla el polling —
    // pulsarlo sobre la equivocada rompia justo la que funcionaba.
    //
    // La linea DICE QUE PASA CON EL, no solo que lo hay: "pull request open" a
    // secas dejaria al usuario suponiendo cual de las dos cosas ocurre. Y las dos
    // se dicen con el mismo peso —amarillo la que abandona, normal la que
    // conserva— porque solo una de ellas se pierde algo.
    match s.pr_effect {
        // El veredicto es un LITERAL y cabe en el minimo declarado, pero se pasa
        // igual por el recorte: por debajo de 80 columnas el interior es mas
        // estrecho y ratatui lo cortaba por el borde SIN MARCA, dejando `ckan
        // stop`. Un descarte silencioso tambien en el eje horizontal. Ver
        // `confirm_value_for`.
        crate::app::PrEffect::Dropped => lines.push(Line::from(vec![
            label("pull request"),
            Span::styled(
                clip_value("stays open on GitHub, ckan stops watching it", budget),
                Style::default().fg(Color::Yellow),
            ),
        ])),
        // "kept" es literal y tiene que seguir siendolo: esta poblacion no pierde
        // el PR, ni el veredicto, ni la marca de agua — solo faltaba un
        // directorio. Si algun dia este camino volviera a retirar el rastro del
        // review, esta linea prometeria de mas y habria que decirlo aqui: una
        // instruccion que promete de mas es una instruccion que no funciona.
        crate::app::PrEffect::Resumed => lines.push(Line::from(vec![
            label("pull request"),
            value("kept, and ckan starts watching it again".to_string()),
        ])),
        // Sin Pull Request no hay nada que decir: una story que nunca se publico
        // tiene que ver exactamente el mismo cuadro que antes de que esto
        // existiera, y anunciar lo que no hay es ruido.
        crate::app::PrEffect::None => {}
    }

    // Y AHORA lo que NO se va a bajar, DETRAS del aviso. El orden de sacrificio
    // era el contrario del que la doc de `clip_value` declara: cedia lo
    // irreversible y sobrevivia lo repetido. Ver `SKIPPED_ROWS`.
    //
    // Se dicen igual de pronto en el tiempo —el usuario no ha aceptado nada
    // todavia— y siguen pegadas a la fila `images`, que es de lo que hablan: entre
    // medias solo cabe una fila, la del Pull Request.
    lines.extend(skipped_lines);

    lines.push(Line::from(""));
    // La frase de cierre CABE ENTERA en las 60 columnas del interior, y por eso
    // se acorto. La anterior median 77: hacia wrap y la segunda fila se caia por
    // abajo, dejando "...in that worktree. The" — gramaticalmente incompleta, que
    // es peor que un corte por el final. El dato que se solto —que el pane es
    // NUEVO— ya se deduce de que la sesion se abre, mientras que el worktree y el
    // foco son los dos que el usuario no puede adivinar. MEDIDA en el test
    // `the_closing_sentence_fits_in_one_row`.
    //
    // Y se recorta CONTRA EL INTERIOR ENTERO —no contra `budget`— porque no lleva
    // etiqueta: ocupa la fila completa. Por debajo de 80 columnas no cabe ni
    // acortada, y sin esto ratatui la partia por el borde dejando `…in that
    // worktree. Foc`, que es justo el corte gramaticalmente incompleto que se
    // arreglo en el eje vertical. Ver `confirm_value_for`.
    lines.push(Line::from(Span::styled(
        clip_value(CONFIRM_CLOSING, inner.width as usize),
        Style::default().fg(DIM),
    )));

    // EL SOBRANTE SE DICE. El cuadro no hace scroll, asi que a una altura menor de
    // la que este caso pide —una terminal de menos de 24 filas— seguiria cayendose
    // algo por abajo. Antes desaparecia sin marca; ahora la ultima fila visible
    // dice cuantas faltan, que es la diferencia entre un descarte silencioso y uno
    // que el usuario puede ver. A 80x24 no aparece: el peor caso real cabe.
    //
    // EL CONSEJO YA NO DICE "make the terminal taller", Y ES UN ARREGLO: era FALSO.
    // `centered()` reparte por PORCENTAJES y el redondeo de `Layout` NO es
    // monotono. MEDIDO con el ratatui de verdad, este mismo cuadro:
    //
    //   term_h=22 -> interior=14
    //   term_h=23 -> interior=15
    //   term_h=24 -> interior=14    <- MAS ALTA, MENOS SITIO
    //   term_h=29 -> interior=19
    //   term_h=30 -> interior=19    <- MAS ALTA, IGUAL DE SITIO
    //
    // Y el peor punto cae justo en 24, el minimo declarado: el usuario a 23 filas
    // veia el aviso, leia "agranda la terminal", OBEDECIA y PERDIA la unica linea
    // que le decia que iba a soltar un PR abierto. Un consejo que EMPEORA la
    // situacion es el peor caso — miente dos veces. Ver
    // `the_confirm_interior_is_not_monotonic_in_the_terminal_height`, que MIDE la
    // no-monotonia para que nadie vuelva a escribir ese consejo de memoria.
    //
    // Lo que se dice en su lugar es lo unico CIERTO y ACCIONABLE: que hay detalle
    // recortado y donde esta entero. La tarjeta de Jira si tiene los adjuntos y la
    // descripcion completos, y llegar a ella no depende de ningun redondeo.
    let visible = inner.height as usize;
    if lines.len() > visible && visible > 0 {
        // El aviso OCUPA una fila, asi que las tapadas son las que sobran mas la
        // que el propio aviso desplaza: contarlo sin eso prometeria una menos.
        let hidden = lines.len() - visible + 1;
        lines.truncate(visible.saturating_sub(1));
        // Tampoco lleva etiqueta: se recorta contra el interior entero, por lo
        // mismo que la frase de cierre.
        lines.push(Line::from(Span::styled(
            clip_value(
                &format!(
                    "… {} more {} cut off (the full story is on the Jira card)",
                    hidden,
                    plural_rows(hidden)
                ),
                inner.width as usize,
            ),
            Style::default().fg(Color::Yellow),
        )));
    }

    // SIN `wrap`. Cada fila se recorta ya al presupuesto del ancho QUE HAY —
    // `confirm_value_for(inner.width)`, no una constante de 80 columnas— con marca
    // (ver `clip_value`), y dejar el wrap puesto reintroduciria el defecto por la
    // puerta de atras: una fila que se partiera en dos volveria a empujar el aviso
    // del Pull Request fuera del cuadro, esta vez despues de haber contado el
    // sobrante.
    f.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// La frase de cierre del cuadro de confirmacion. Fuera de la funcion para que el
/// test pueda medir SU ancho y no una copia.
const CONFIRM_CLOSING: &str = "A Claude session opens in that worktree. Focus stays here.";

/// La frase de cierre del cuadro del MERGE.
///
/// DICE QUE NO SE DESHACE, que es lo unico que este cuadro tiene que transmitir y
/// que el de arranque no necesita: alli todo lo que se crea se puede borrar. Fuera
/// de la funcion para que el test mida SU ancho y no una copia.
///
/// Y dice lo que ckan NO va a hacer con el worktree, porque es la pregunta que un
/// usuario se hace justo aqui y la respuesta no es evidente: ckan no borra
/// directorios del usuario. La limpieza es otra cosa y va aparte (T14b).
const MERGE_CLOSING: &str = "This cannot be undone. Your worktree is left alone.";

/// El aviso de que NADIE ha revisado el Pull Request que se va a mergear.
///
/// Se ofrece el merge igualmente porque en un repo de un solo desarrollador la
/// aprobacion no puede llegar nunca —GitHub no deja aprobar tu propio PR— y una
/// puerta que no se puede abrir no protege: solo deja la story parada.
///
/// Dice NOBODY HAS REVIEWED y no "not approved": *un mensaje dice lo que pasa, no
/// el nombre interno del estado*. "Not approved" se lee como un tramite pendiente;
/// lo que de verdad importa es que ningun par ha mirado ese codigo.
///
/// Fuera de la funcion para que el test mida SU ancho y no una copia.
const MERGE_UNREVIEWED: &str = "NOT APPROVED — nobody has reviewed this pull request.";

/// LAS TECLAS DEL CUADRO DEL MERGE, en UN solo sitio.
///
/// La pintan DOS superficies —el pie del cuadro y la barra de estado— y antes eran
/// dos literales iguales escritos aparte. Eso dejaba expresable que una anunciara
/// `m` y la otra `y` sobre el mismo momento, que es justo la contradiccion que la
/// barra propia del `MergeConfirm` vino a cerrar. Con una constante, cambiar la
/// tecla cambia las dos a la vez.
///
/// Dice `y` porque `y` es lo que acepta en `main.rs`, y NO la `m` que abrio el
/// cuadro: ver el brazo `MergeConfirm` de `on_key`. La tecla que se nombra tiene
/// que existir, y ademas tiene que ser LA QUE CONFIRMA.
pub(crate) const MERGE_CONFIRM_KEYS: &str = "[y] merge · any other key cancels";

/// Alto del cuadro de publicar. Poblacion FIJA (story, rama, worktree, cierre),
/// asi que constante; sobra a 80x24.
const PUBLISH_CONFIRM_HEIGHT: u16 = 45;

/// Teclas del cuadro de publicar. La que confirma es `y`, NO la `p` que abrio el
/// cuadro —una confirmacion que se acepta con su propia tecla no confirma nada—.
pub(crate) const PUBLISH_CONFIRM_KEYS: &str = "[y] publish · any other key cancels";

/// La frase de cierre del cuadro de publicar.
const PUBLISH_CLOSING: &str = "This pushes the branch and opens a pull request.";

/// Confirmacion de PUBLICAR una story (push + Pull Request).
///
/// AMARILLO y no rojo: publicar no destruye nada —empuja una rama y abre un PR, y
/// las dos cosas se rehacen—. Misma familia que `prepare`. Lo que se confirma es
/// que va HACIA FUERA (a GitHub), no que sea irreversible.
fn draw_publish_confirm(f: &mut Frame, area: Rect, p: &Publish) {
    let a = centered(area, 78, PUBLISH_CONFIRM_HEIGHT);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            format!(" Publish {}? ", p.story_key),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            format!(" {} ", PUBLISH_CONFIRM_KEYS),
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let label =
        |t: &str| Span::styled(format!("{:<w$}", t, w = CONFIRM_LABEL), Style::default().fg(FAINT));
    let budget = confirm_value_for(inner.width);
    let value = |t: String| Span::styled(clip_value(&t, budget), Style::default().fg(TEXT));
    let full = inner.width as usize;

    let lines = vec![
        Line::from(vec![
            label("story"),
            value(format!("{}  {}", p.story_key, p.summary)),
        ]),
        Line::from(vec![label("branch"), value(p.branch.clone())]),
        Line::from(vec![
            label("worktree"),
            value(p.worktree_path.display().to_string()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            clip_value(PUBLISH_CLOSING, full),
            Style::default().fg(Color::Yellow),
        )),
    ];

    f.render_widget(Paragraph::new(lines), inner);
}

/// Confirmacion del MERGE de un Pull Request.
///
/// # POR QUE ESTE CUADRO EXISTE
///
/// Porque el merge es la primera escritura IRREVERSIBLE del proyecto. Una accion
/// con consecuencias avisa ANTES de aceptar, y el aviso TIENE QUE CABER: por eso
/// este cuadro es corto a proposito y no una copia del de arranque.
///
/// Ensena las TRES cosas que el usuario no puede adivinar y que deciden si acepta:
/// **que Pull Request** (por su rama, que es lo que `gh pr merge` recibe), **desde
/// que worktree** se va a invocar, y **a que estado va la tarjeta**. Sin la rama no
/// sabe sobre que cae el merge; sin el destino no sabe que le van a mover la
/// tarjeta.
///
/// # El presupuesto de ALTO
///
/// El cuadro no hace scroll, igual que el de arranque, asi que todo lo que se
/// pinta tiene que caber. Este tiene POBLACION FIJA —no hay adjuntos, ni
/// descripcion, ni una lista de descartes que crezca con la story— asi que su alto
/// es constante: 6 filas de contenido mas la frase de cierre. Con
/// `MERGE_CONFIRM_HEIGHT` sobra a 80x24, y esta MEDIDO en
/// `the_merge_confirmation_fits_at_80x24`.
///
/// Aun asi lleva el mismo aviso de sobrante que el de arranque, por si la terminal
/// fuera mas baja del minimo declarado: un descarte silencioso es peor que no
/// hacer nada, y aqui lo que se caeria por abajo seria justo la frase que dice que
/// esto no se deshace.
fn draw_merge_confirm(f: &mut Frame, area: Rect, m: &Merge) {
    let a = centered(area, 78, MERGE_CONFIRM_HEIGHT);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        // ROJO y no el amarillo del arranque, y es la unica diferencia visual
        // deliberada entre los dos cuadros: aquel crea cosas que se borran y este
        // no se deshace. El color es lo primero que el ojo lee.
        .border_style(Style::default().fg(Color::Red))
        .title(Span::styled(
            format!(" Merge {}? ", m.story_key),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
        // LA TECLA QUE SE NOMBRA AQUI TIENE QUE EXISTIR EN `main.rs`, y esta es
        // `y`: la MISMA que confirma el arranque, y NO la `m` que abrio el cuadro.
        // Una confirmacion que se acepta con la tecla que la abre no confirma nada
        // —`mm` de una tecleada mergeaba sin pintar un frame— y la cadena se rompe
        // pidiendo otra. Ver el brazo `MergeConfirm` de `main.rs`.
        //
        // La cadena sale de `MERGE_CONFIRM_KEYS`, que es lo que este cuadro y la
        // barra comparten: dos literales iguales escritos aparte dejarian que uno
        // anunciara una tecla y el otro otra.
        .title_bottom(Span::styled(
            format!(" {} ", MERGE_CONFIRM_KEYS),
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let label =
        |t: &str| Span::styled(format!("{:<w$}", t, w = CONFIRM_LABEL), Style::default().fg(FAINT));
    // El presupuesto sale del ancho QUE HAY, no de una constante calculada para 80
    // columnas: el ancho del cuadro es un PORCENTAJE. Es el mismo defecto (M3) que
    // `confirm_value_for` cerro en el cuadro de arranque, y esta funcion no puede
    // reintroducirlo por la puerta de al lado.
    let budget = confirm_value_for(inner.width);
    let value = |t: String| Span::styled(clip_value(&t, budget), Style::default().fg(TEXT));

    let mut lines = vec![
        Line::from(vec![
            label("story"),
            value(format!("{}  {}", m.story_key, m.summary)),
        ]),
        Line::from(""),
    ];

    // EL AVISO VA ARRIBA DEL TODO, antes que la rama y que el worktree.
    //
    // Este cuadro DESCARTA POR ABAJO cuando no cabe (ver el recorte del final), asi
    // que lo que se pone al principio es lo unico que no se puede caer. Y es el
    // sitio correcto por lo que dice: que NADIE ha revisado esto. Un merge sin
    // revisar es legitimo en un repo de un solo desarrollador —GitHub no deja
    // aprobar tu propio PR, o sea que la aprobacion no llegaria nunca— pero deja
    // de serlo en cuanto haya alguien mas, y entonces el usuario tiene que
    // enterarse ANTES de pulsar `y`, no despues.
    if m.unreviewed {
        lines.push(Line::from(Span::styled(
            clip_value(MERGE_UNREVIEWED, inner.width as usize),
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
    }

    lines.extend([
        // LA RAMA PRIMERO de los tres datos: es lo que `gh pr merge` recibe y lo
        // que decide sobre que cae la operacion. En rojo, porque es EL dato que
        // hay que mirar antes de aceptar.
        //
        // Y RECORTADA POR EL MEDIO (`clip_middle`) y no por el final como los
        // demas valores: la parte que distingue una rama de otra de la misma story
        // esta AL FINAL. Con el recorte de siempre,
        // `…-continuous-playback-button-v1` y su `-v2` se dibujaban identicas —o
        // sea que el unico dato que el cuadro marca en rojo dejaba de decidir nada—.
        // MEDIDO a 80x24: presupuesto de 47 columnas, y las dos ramas del ejemplo
        // miden 57.
        Line::from(vec![
            label("merges"),
            Span::styled(clip_middle(&m.branch, budget), Style::default().fg(Color::Red)),
        ]),
        Line::from(vec![
            label("worktree"),
            value(m.worktree_path.display().to_string()),
        ]),
        // El destino se nombra como la LISTA de candidatos y no como un estado
        // concreto, igual que en el cuadro de arranque: el nombre del estado
        // terminal lo configura cada proyecto, y prometer `Done` a uno que solo
        // tenga `Resolved` seria ensenar algo que no va a pasar.
        Line::from(vec![
            label("card"),
            value(format!("→  first of: {}", m.target)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            // Se recorta CONTRA EL INTERIOR ENTERO y no contra `budget`: no lleva
            // etiqueta, asi que ocupa la fila completa. Mismo motivo que la frase
            // de cierre del cuadro de arranque.
            clip_value(MERGE_CLOSING, inner.width as usize),
            Style::default().fg(Color::Red),
        )),
    ]);

    // EL SOBRANTE SE DICE, igual que en el cuadro de arranque: por debajo del
    // minimo declarado seguiria cayendose algo por abajo, y aqui lo que se caeria
    // es la frase que avisa de que esto no se deshace. Un descarte silencioso es
    // peor que no hacer nada, y sobre esta operacion es lo peor que puede pasar.
    let visible = inner.height as usize;
    if lines.len() > visible && visible > 0 {
        let hidden = lines.len() - visible + 1;
        lines.truncate(visible.saturating_sub(1));
        lines.push(Line::from(Span::styled(
            clip_value(
                &format!(
                    "… {} more {} cut off · this cannot be undone",
                    hidden,
                    plural_rows(hidden)
                ),
                inner.width as usize,
            ),
            Style::default().fg(Color::Red),
        )));
    }

    // SIN `wrap`, por lo mismo que el cuadro de arranque: cada fila se recorta ya
    // al presupuesto del ancho que hay, y dejar el wrap puesto haria que una fila
    // partida en dos empujara la frase de cierre fuera del cuadro.
    f.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// Alto del cuadro del merge, en porcentaje del area.
///
/// 45 y no el 70 del cuadro de arranque, y no es un numero de gusto: la poblacion
/// de este cuadro es FIJA —siete filas contando los blancos y la frase de cierre—
/// mientras que aquel crece con los adjuntos y la descripcion de la story. Un
/// cuadro alto con siete filas dentro deja un hueco vacio que hace que lo escrito
/// pese menos, y esto es justo el cuadro que tiene que leerse entero.
///
/// A 80x24 el 45% da 10 filas de area, o sea 8 de interior para 7 de contenido:
/// una de margen. MEDIDO en `the_merge_confirmation_fits_at_80x24`, que cuenta las
/// filas del dibujado real y no se cree este numero.
const MERGE_CONFIRM_HEIGHT: u16 = 45;

/// "1 row" / "2 rows" para el aviso del sobrante. Existe por lo mismo que
/// `orchestrator::images`: una `s` de mas en el singular queda descuidada.
fn plural_rows(n: usize) -> &'static str {
    if n == 1 {
        "row"
    } else {
        "rows"
    }
}

/// El porcentaje del area que ocupa el cuadro de la ayuda, `(ancho, alto)`.
///
/// Es una constante porque lo necesitan DOS sitios: el dibujado y el calculo del
/// alto visible que acota el scroll. Con el numero escrito dos veces, cambiar el
/// cuadro dejaba al scroll parando donde ya no toca.
///
/// # EL ANCHO SUBIO DE 62 A 86, Y ES UN ARREGLO, NO UN GUSTO
///
/// MEDIDO a 80 columnas: con el 62 el interior daba **48 columnas** y las lineas
/// de la ayuda miden **hasta 64**, asi que ~16 columnas de muchisimas lineas se
/// perdian POR LA DERECHA, en silencio y sin marca. El scroll arregla el eje
/// vertical y este numero el horizontal: son el MISMO defecto —*un texto que no
/// se renderiza no existe*— en los dos ejes, y arreglar solo uno seria la
/// instancia y no la clase. Con 86 el interior da **66**, que cubre las 64.
///
/// El alto sube por el mismo motivo practico: cuantas mas lineas quepan de una
/// vez, menos scroll hace falta para lo mismo.
const HELP_BOX: (u16, u16) = (86, 90);

/// La linea mas ancha que la ayuda puede tener sin perder texto por la derecha.
///
/// Es el numero que ata el ancho del cuadro contra el CONTENIDO, y esta medido
/// llamando a ratatui en `no_help_line_is_cut_off_on_the_right`. Vive aqui para
/// que quien añada un parrafo a la ayuda encuentre el limite escrito.
#[cfg(test)]
const HELP_MAX_LINE: usize = 66;

/// El texto de ayuda que le toca a cada tablero.
///
/// Es UNA funcion y no un `if` dentro del dibujado porque ahora hay dos consumidores:
/// el dibujado y el CONTEO de lineas que acota el scroll. Si cada uno eligiera el
/// texto por su cuenta, el scroll podria estar acotando por la longitud del otro
/// —y el usuario se quedaria sin leer el final justo del que tiene delante.
fn help_text(source: &Source) -> &'static str {
    match source {
        // La ayuda del tablero de Jira es la suya: repetir la del tablero de tmux
        // describiria teclas que ahi no hacen nada.
        Source::Jira(_) => JIRA_HELP,
        Source::Tmux => TMUX_HELP,
    }
}

/// Cuantas lineas tiene la ayuda de ese tablero.
///
/// La cuenta vive aqui —dueño del texto— y la usa `app::help_max_scroll` para
/// saber donde para el scroll. Cruzar la frontera con el texto entero seria peor:
/// `app.rs` no tiene por que conocerlo.
///
/// `lines()` cuenta las lineas del CONTENIDO, que es la misma unidad en la que
/// `Paragraph::scroll` desplaza. No es lo mismo que filas de pantalla, y por eso
/// el `Paragraph` de la ayuda NO lleva `wrap`: con wrap una linea larga ocuparia
/// dos filas y las dos cuentas dejarian de coincidir, que es como el indicador
/// empezaria a mentir.
pub fn help_line_count(source: &Source) -> usize {
    help_text(source).lines().count()
}

/// Cuantas lineas de la ayuda caben a la vez en un terminal de ese alto.
///
/// # SE MIDE LLAMANDO A RATATUI, no con una regla de tres
///
/// El cuadro es un PORCENTAJE, y el reparto por porcentaje de `centered()` NO es
/// monotono: este proyecto ya midio que `term_h=24` da MENOS sitio que `23`. Dos
/// modelos aritmeticos dieron monotonia y los dos estaban mal. Asi que aqui se
/// construye el mismo `Rect` que el dibujado y se le pregunta al mismo `centered`
/// y al mismo `Block`, en vez de reproducir su aritmetica.
pub fn help_viewport_for_terminal(term_height: u16, term_width: u16) -> u16 {
    // EL AREA ENTERA, sin descontar la barra de estado. MEDIDO: `draw` le pasa a
    // los overlays `f.area()` —el area COMPLETA— y no el `inner` del bloque
    // exterior, asi que el cuadro de la ayuda se dibuja ENCIMA de la barra y del
    // marco. Descontar una fila daba 11 donde el dibujado ensena 12, y el scroll
    // habria parado una linea antes del final para siempre. Esto es exactamente
    // por lo que el alto se mide llamando a ratatui y se ata con un test que
    // compara las dos fuentes (`the_help_viewport_is_measured_and_not_modelled`).
    let area = Rect {
        x: 0,
        y: 0,
        width: term_width,
        height: term_height,
    };
    let a = centered(area, HELP_BOX.0, HELP_BOX.1);
    Block::default().borders(Borders::ALL).inner(a).height
}

/// El indicador de posicion del scroll de la ayuda.
///
/// # POR QUE EXISTE
///
/// Porque sin el el usuario no sabe QUE HAY MAS, que es el defecto original en su
/// version reducida: un texto que existe y no se sabe alcanzar da igual que no
/// exista. Dice donde esta (`12%`) y, mientras quede algo debajo, con que tecla
/// llegar.
///
/// Se dibuja en el PIE DEL CUADRO, junto a `[esc] close`, porque es donde el
/// usuario ya esta mirando cuando busca como salir.
fn help_position(scroll: u16, viewport: u16, lines: usize) -> String {
    let lines = lines as u16;
    if viewport == 0 || lines <= viewport {
        // Cabe entero: no hay posicion que dar, y anunciar `100%` sobre un texto
        // que nunca se movio seria ruido.
        return String::new();
    }
    let max = lines.saturating_sub(viewport);
    let pct = if max == 0 {
        100
    } else {
        (scroll as u32 * 100 / max as u32) as u16
    };
    if scroll >= max {
        format!(" end · {}% ", pct)
    } else {
        // La tecla se nombra porque la ayuda es justo el sitio donde el usuario no
        // sabe todavia que puede hacer.
        format!(" {}% · [j/k] scroll ", pct)
    }
}

/// Alto del cuadro de la limpieza, en porcentaje del area.
///
/// El mismo 45 que el del merge y por el mismo motivo: la poblacion es FIJA —no
/// crece con la story— y un cuadro alto con siete filas dentro deja un hueco que
/// hace pesar menos lo escrito. MEDIDO a 80x24 en
/// `the_cleanup_confirmation_shows_the_exact_path_at_80x24`.
const CLEANUP_CONFIRM_HEIGHT: u16 = 45;

/// LAS TECLAS DEL CUADRO DE LA LIMPIEZA, en UN solo sitio.
///
/// Mismo patron que `MERGE_CONFIRM_KEYS` y por la misma razon: lo pintan el pie
/// del cuadro y la barra de estado, y dos literales iguales escritos aparte dejan
/// expresable que uno anuncie una tecla y el otro otra.
///
/// Dice `y` porque `y` es lo que acepta `main.rs`, y NO la `w` que abrio el
/// cuadro. Ver el brazo `CleanupConfirm` de `on_key`.
pub(crate) const CLEANUP_CONFIRM_KEYS: &str = "[y] remove · any other key cancels";

/// Lo que el cuadro dice cuando el worktree esta LIMPIO. Es la unica frase que
/// admite el `y`.
const CLEANUP_CLOSING: &str = "This cannot be undone. The remote branch is left alone.";

/// Lo que dice cuando hay trabajo dentro. NO es un aviso mas fuerte: es una
/// NEGATIVA, y por eso el texto no invita a confirmar sino que dice que no va a
/// pasar nada. La confirmacion protege de un descuido; no protege de que el
/// usuario no sepa lo que hay dentro.
const CLEANUP_REFUSED: &str = "ckan will NOT remove this. Commit or remove it by hand.";

/// Lo que dice cuando no se pudo saber. "No lo se" no es "no hay nada", y sobre un
/// borrado esa diferencia lo es todo.
const CLEANUP_UNKNOWN: &str = "ckan cannot tell what is inside, so it will NOT remove it.";

/// Confirmacion antes de BORRAR el worktree de una story y su rama local.
///
/// # POR QUE ESTE CUADRO EXISTE
///
/// Porque borrar un directorio del disco del usuario es IRREVERSIBLE, y el
/// principio del proyecto no admite matiz: lo reversible lo hace el polling, lo
/// irreversible lo confirma el usuario.
///
/// # LOS DOS DATOS QUE EL USUARIO PIDIO LEER
///
/// **LA RUTA EXACTA** y **EL NUMERO** de cambios sin commitear. No un generico:
/// *"si hay 3 ficheros modificados, quiero leer «3», no «hay cambios»"*. El numero
/// deja calibrar lo que se juega; la ruta es lo unico que permite detectar que
/// ckan apunta al sitio equivocado — que es el fallo que un borrado convierte en
/// irreparable.
///
/// # LA RUTA VA EN SU PROPIA FILA, sin etiqueta
///
/// Y es deliberadamente distinto del cuadro del merge, donde `worktree` es una
/// fila etiquetada mas. Aqui la ruta no es contexto: es LO QUE SE VA A DESTRUIR,
/// asi que se le da el ancho ENTERO del interior en vez de los ~46 columnas que
/// deja una etiqueta. MEDIDO: a 80x24 el interior son 59 columnas, y con etiqueta
/// una ruta de las del usuario (`/home/ubuntu/work/proyectos/…-rm-9`) se recortaba
/// justo por donde se distingue de otra.
fn draw_cleanup_confirm(f: &mut Frame, area: Rect, c: &Cleanup) {
    let a = centered(area, 78, CLEANUP_CONFIRM_HEIGHT);
    f.render_widget(Clear, a);
    // Sucio y "no se sabe" comparten la NEGATIVA; solo el limpio se puede aceptar.
    let refused = !matches!(c.changes, Some(0));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        // ROJO como el del merge: es lo primero que el ojo lee, y esto tampoco se
        // deshace.
        .border_style(Style::default().fg(Color::Red))
        .title(Span::styled(
            format!(" Remove the worktree of {}? ", c.story_key),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
        // El pie ANUNCIA LA TECLA solo cuando hay algo que aceptar. Sobre una
        // negativa, ofrecer `[y] remove` seria prometer una accion que no va a
        // ocurrir — una instruccion que no funciona es peor que ninguna.
        .title_bottom(Span::styled(
            if refused {
                " any key closes ".to_string()
            } else {
                format!(" {} ", CLEANUP_CONFIRM_KEYS)
            },
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let label =
        |t: &str| Span::styled(format!("{:<w$}", t, w = CONFIRM_LABEL), Style::default().fg(FAINT));
    // El presupuesto sale del ancho QUE HAY y no de una constante para 80
    // columnas: el ancho del cuadro es un PORCENTAJE. Mismo criterio que en el
    // cuadro del merge.
    let budget = confirm_value_for(inner.width);
    let value = |t: String| Span::styled(clip_value(&t, budget), Style::default().fg(TEXT));
    let full = inner.width as usize;

    // EL NUMERO, con su palabra: "3 uncommitted changes", no "dirty".
    let changes = match c.changes {
        Some(0) => ("clean".to_string(), Color::Green),
        Some(n) => (
            format!("{} uncommitted {}", n, crate::worktree::plural_changes(n)),
            Color::Red,
        ),
        // "No se pudo saber" se dice, no se colapsa en ninguno de los otros dos:
        // un fallo de un comando externo no es un valor de negocio.
        None => ("unknown — git did not answer".to_string(), Color::Red),
    };

    let mut lines = vec![
        Line::from(vec![
            label("story"),
            value(format!("{}  {}", c.story_key, c.summary)),
        ]),
        Line::from(vec![
            label("changes"),
            Span::styled(clip_value(&changes.0, budget), Style::default().fg(changes.1)),
        ]),
        Line::from(vec![label("branch"), value(format!("{} (local)", c.branch))]),
        Line::from(""),
        Line::from(Span::styled("removes", Style::default().fg(FAINT))),
        // LA RUTA, EN SU PROPIA FILA Y CON EL ANCHO ENTERO. Recortada POR EL MEDIO
        // como la rama del cuadro del merge y por lo mismo: lo que distingue un
        // worktree de otro de la misma story esta AL FINAL (`…-rm-9` contra
        // `…-rm-90`), asi que un recorte por la cola dibujaria dos rutas
        // identicas — y seria exactamente el dato que decide si el usuario acepta.
        Line::from(Span::styled(
            clip_middle(&c.path_display(), full),
            Style::default().fg(Color::Red),
        )),
        Line::from(""),
        Line::from(Span::styled(
            clip_value(
                if refused {
                    match c.changes {
                        None => CLEANUP_UNKNOWN,
                        _ => CLEANUP_REFUSED,
                    }
                } else {
                    CLEANUP_CLOSING
                },
                full,
            ),
            Style::default().fg(Color::Red),
        )),
    ];

    // EL SOBRANTE SE DICE, igual que en los otros dos cuadros: por debajo del
    // minimo declarado seguiria cayendose algo por abajo, y aqui lo que se caeria
    // seria justo la frase que dice si esto se va a hacer o no.
    let visible = inner.height as usize;
    if lines.len() > visible && visible > 0 {
        let hidden = lines.len() - visible + 1;
        lines.truncate(visible.saturating_sub(1));
        lines.push(Line::from(Span::styled(
            clip_value(
                &format!(
                    "… {} more {} cut off · this cannot be undone",
                    hidden,
                    plural_rows(hidden)
                ),
                full,
            ),
            Style::default().fg(Color::Red),
        )));
    }

    // SIN `wrap`, por lo mismo que los otros dos cuadros: cada fila se recorta ya
    // al presupuesto del ancho que hay, y el wrap partiria una en dos empujando la
    // frase de cierre fuera del cuadro.
    f.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// Alto del cuadro de la preparacion, en porcentaje del area.
///
/// El mismo 45 que los de merge y limpieza y por el mismo motivo: la poblacion de
/// filas es FIJA —no crece con la story— y un cuadro mas alto dejaria un hueco que
/// hace pesar menos lo escrito.
const PREPARE_CONFIRM_HEIGHT: u16 = 45;

/// LAS TECLAS DEL CUADRO DE LA PREPARACION, en UN solo sitio.
///
/// Mismo patron que `MERGE_CONFIRM_KEYS` y `CLEANUP_CONFIRM_KEYS`, y por la misma
/// razon: lo pintan el pie del cuadro y la barra de estado, y dos literales
/// iguales escritos aparte dejan expresable que uno anuncie una tecla y el otro
/// otra.
///
/// Dice `y` porque `y` es lo que acepta `main.rs`, y NO la `p` que abrio el cuadro:
/// repetir la tecla que acabas de pulsar es lo que hace cualquiera cuando no
/// parece haber respondido. Es la leccion que el cuadro del merge ya pago.
///
/// Y dice `prepare`, no `deploy`: la tecla que se nombra tiene que decir lo que
/// hace de verdad.
pub(crate) const PREPARE_CONFIRM_KEYS: &str = "[y] prepare · any other key cancels";

/// Lo que dice el cuadro justo antes de aceptar.
///
/// # DICE LAS DOS COSAS: QUE CKAN NO DESPLIEGA, Y QUE EL DISPARO ES DEL USUARIO
///
/// Lo primero porque es lo que el usuario pidio leer: *"si veo una marca que parece
/// «desplegado» y no lo esta, me fio de algo que no paso"*. Lo segundo porque sin
/// ello no sabe QUE HACER DESPUES — y **aqui es donde decide**, que es donde un
/// aviso vale. La version anterior decia *"Nothing is deployed. The session waits
/// for you."*: afirmaba el estado de AHORA sin decir que ckan no va a desplegar
/// nunca, y dejaba el disparo sin dueno. La unica frase que nombraba al dueno
/// —*"the person at this terminal fires the deployment"*— vive dentro del fichero
/// del prompt, que lee el Claude del pane y NO el usuario.
///
/// El cuadro del merge y el de `w` ya llevan su frase de cierre; esta es la de este.
///
/// MEDIDO EN LA PANTALLA DIBUJADA a 80x24: 57 columnas para las 60 del interior, y
/// el cuadro sale con sus NUEVE filas —las que hay— asi que no empuja a ninguna
/// fuera. Lo ata `the_prepare_box_says_ckan_will_not_deploy_before_accepting`.
const PREPARE_CLOSING: &str = "ckan does NOT deploy. You fire the deploy from that pane.";

/// Lo que la fila de la url dice cuando no consta.
///
/// Es una frase y no un hueco vacio: un dato que falta se DICE. Y no se inventa
/// —componerla desde la rama daria un enlace plausible y equivocado justo antes de
/// un despliegue—, que es la misma decision que toma el prompt (ver
/// `orchestrator::NO_PR_URL`). Aqui el texto es mas corto porque la fila del cuadro
/// tiene etiqueta y menos presupuesto que una linea del prompt.
///
/// MEDIDO: 41 columnas, para las 47 que deja la etiqueta a 80x24. Cabe entera, que
/// es lo que hace falta: una explicacion cortada a media palabra se lee peor que
/// ninguna.
const PREPARE_NO_URL: &str = "not recorded — published by an older ckan";

/// Confirmacion antes de PREPARAR el despliegue de una story.
///
/// # QUE SE ACEPTA AQUI, Y QUE NO
///
/// Se acepta escribir un fichero y abrir un pane. **NO se acepta desplegar**: ckan
/// no habla con Jenkins por ningun camino, y `PREPARE_CLOSING` lo dice con todas
/// las letras ANTES de aceptar —y dice tambien de quien es el disparo, que es lo que
/// el usuario no sabia—. El disparo real lo da el, despues, dentro de esa sesion.
///
/// # LA RUTA DEL PROMPT VA EN SU PROPIA FILA
///
/// Mismo patron que la ruta de `draw_cleanup_confirm` y por el mismo motivo: es el
/// dato que el usuario tiene que poder LEER Y VERIFICAR —es donde va a quedar
/// escrito lo que la sesion hara, y su unica salida si el pane no llega a abrirse—
/// asi que se le da el ancho ENTERO del interior en vez de las ~46 columnas que
/// deja una etiqueta.
///
/// Y RECORTADA POR EL MEDIO (`clip_middle`), como aquella: lo que distingue el
/// prompt de una story del de otra esta AL FINAL (`…deploy-RM-9.md` contra
/// `…deploy-RM-90.md`), asi que un recorte por la cola dibujaria dos rutas
/// identicas — y es justo el dato que decide si el usuario acepta.
///
/// LA BARRA NO ES SITIO PARA ESTA RUTA, y esta MEDIDO: el presupuesto de la LINEA
/// ENTERA son 77 columnas (status + teclas) y una ruta de estado ronda las 60, o
/// sea que meterla ahi se come las teclas. Ver `DRAWN_STATUS_COLS`.
fn draw_prepare_confirm(f: &mut Frame, area: Rect, p: &Prepare) {
    let a = centered(area, 78, PREPARE_CONFIRM_HEIGHT);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        // AMARILLO y no rojo, al reves que el merge y la limpieza: aquellos avisan
        // de algo que no se deshace y este no destruye nada. Es la misma familia de
        // color que la marca `⚑` que esto acaba poniendo en la tarjeta — lo que
        // significa es "algo va a esperar por ti", no "cuidado".
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            // "Prepare", no "Deploy": el titulo del cuadro es lo primero que se
            // lee, y un verbo que miente ahi contamina todo lo que viene debajo.
            format!(" Prepare the deployment of {}? ", p.story_key),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            format!(" {} ", PREPARE_CONFIRM_KEYS),
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let label =
        |t: &str| Span::styled(format!("{:<w$}", t, w = CONFIRM_LABEL), Style::default().fg(FAINT));
    // El presupuesto sale del ancho QUE HAY y no de una constante para 80
    // columnas: el ancho del cuadro es un PORCENTAJE. Mismo criterio que en los
    // otros dos cuadros.
    let budget = confirm_value_for(inner.width);
    let value = |t: String| Span::styled(clip_value(&t, budget), Style::default().fg(TEXT));
    let full = inner.width as usize;

    // LA URL, con su ausencia dicha en vez de omitida. Una fila que desapareciera
    // dejaria un cuadro que parece completo, y el usuario no sabria que el prompt
    // sale sin ese dato.
    let (url, url_color) = match &p.pr_url {
        Some(u) => (u.clone(), TEXT),
        None => (PREPARE_NO_URL.to_string(), FAINT),
    };

    let mut lines = vec![
        Line::from(vec![
            label("story"),
            value(format!("{}  {}", p.story_key, p.summary)),
        ]),
        Line::from(vec![label("branch"), value(p.branch.clone())]),
        // LA URL SE RECORTA POR EL MEDIO y no por el final, al reves que las demas
        // filas etiquetadas de este cuadro y por lo mismo que la ruta: lo que
        // IDENTIFICA un Pull Request esta AL FINAL (`…/pull/128` contra
        // `…/pull/1280`), asi que un recorte por la cola dibujaria dos urls
        // identicas — y es el dato que el usuario lee para saber QUE se despliega.
        // MEDIDO a 80x24 con una url real del usuario: al presupuesto de 47
        // columnas que deja la etiqueta, `clip_value` cortaba justo en `…/pull` y
        // el numero desaparecia.
        //
        // La frase de "no consta" NO se recorta por el medio: no es un
        // identificador, es una explicacion, y cortarla por el medio la haria
        // ilegible. Por eso el brazo se elige con el `Option`, que es donde consta
        // cual de las dos cosas es.
        Line::from(vec![
            label("pull request"),
            Span::styled(
                match &p.pr_url {
                    Some(_) => clip_middle(&url, budget),
                    None => clip_value(&url, budget),
                },
                Style::default().fg(url_color),
            ),
        ]),
        Line::from(vec![
            label("repo"),
            value(p.repo.display().to_string()),
        ]),
        Line::from(""),
        Line::from(Span::styled("writes the prompt to", Style::default().fg(FAINT))),
        Line::from(Span::styled(
            clip_middle(&p.path_display(), full),
            Style::default().fg(Color::Yellow),
        )),
        Line::from(""),
        Line::from(Span::styled(
            clip_value(PREPARE_CLOSING, full),
            Style::default().fg(Color::Yellow),
        )),
    ];

    // EL SOBRANTE SE DICE, igual que en los otros dos cuadros: por debajo del
    // minimo declarado seguiria cayendose algo por abajo, y lo que se caeria seria
    // justo la frase que dice que aqui no se despliega nada.
    let visible = inner.height as usize;
    if lines.len() > visible && visible > 0 {
        let hidden = lines.len() - visible + 1;
        lines.truncate(visible.saturating_sub(1));
        lines.push(Line::from(Span::styled(
            clip_value(
                &format!(
                    "… {} more {} cut off · nothing is deployed",
                    hidden,
                    plural_rows(hidden)
                ),
                full,
            ),
            Style::default().fg(Color::Yellow),
        )));
    }

    // SIN `wrap`, por lo mismo que los otros cuadros: cada fila se recorta ya al
    // presupuesto del ancho que hay, y el wrap partiria una en dos empujando la
    // frase de cierre fuera del cuadro.
    f.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// LAS TECLAS DEL CUADRO DE LA COMPROBACION, en UN solo sitio.
///
/// Mismo patron que `PREPARE_CONFIRM_KEYS` y por la misma razon: lo pintan el pie
/// del cuadro y la barra de estado, y dos literales iguales escritos aparte dejan
/// expresable que uno anuncie una tecla y el otro otra.
///
/// Dice `y` porque `y` es lo que acepta `main.rs`, y NO la `v` que abrio el cuadro.
///
/// Y dice `check`, no `verify` ni `test`: la tecla que se nombra tiene que decir
/// lo que hace de verdad, y lo que hace es abrir una sesion que MIRA.
pub(crate) const PROD_CHECK_CONFIRM_KEYS: &str = "[y] check · any other key cancels";

/// Lo que dice el cuadro de la comprobacion justo antes de aceptar.
///
/// # DICE LAS DOS COSAS, Y LA SEGUNDA ES LA QUE NADIE MAS DICE
///
/// Que ckan NO toca produccion —ni para mirar—, y que quien la mira es la sesion
/// del pane, en solo lectura. La primera es la propiedad del producto; la segunda
/// le dice al usuario QUE va a pasar en ese pane.
///
/// # Y NO PROMETE QUE LA SESION OBEDEZCA
///
/// Deliberadamente: el solo-lectura de CKAN es estructural —no hay una sola
/// llamada de red hacia produccion en todo el camino, y `jira.rs` es el unico
/// modulo con HTTP— mientras que el de la SESION depende de que un Claude cumpla
/// una instruccion. Escribir aqui "nothing will be written" seria prometer lo
/// segundo, que es *prometer que se cubre*. Por eso el sujeto de la frase es ckan.
///
/// MEDIDO EN LA PANTALLA DIBUJADA a 80x24: 58 columnas para las 60 del interior.
/// Lo ata `the_prod_check_box_says_ckan_never_touches_production`.
const PROD_CHECK_CLOSING: &str = "ckan never touches production. That pane only reads.";

/// Lo que la fila de la url dice cuando no consta.
///
/// Una frase, no un hueco: un dato que falta se DICE. Y NOMBRA EL ARREGLO —la
/// clave y el bloque del `config.toml`— porque el usuario esta a un `y` de abrir
/// una sesion que no va a saber donde mirar, y aqui es donde puede evitarlo.
///
/// No se inventa ninguna: componerla desde el nombre del proyecto daria una url
/// plausible y equivocada, y la sesion daria por buena la produccion de otro. Es
/// la misma decision que `PREPARE_NO_URL` y que `orchestrator::NO_PROD_URL`; el
/// texto es mas corto que el del prompt porque la fila tiene etiqueta y menos
/// presupuesto.
///
/// MEDIDO: 44 columnas, para las 47 que deja la etiqueta a 80x24.
const PROD_CHECK_NO_URL: &str = "not recorded — add prod_url to [[mapping]]";

/// Confirmacion antes de abrir la COMPROBACION DE PRODUCCION de una story.
///
/// # QUE SE ACEPTA AQUI, Y QUE NO
///
/// Se acepta escribir un fichero, abrir un pane y comentar el hito en Jira. **NO
/// se acepta que ckan hable con produccion**: no lo hace por ningun camino, y
/// `PROD_CHECK_CLOSING` lo dice ANTES de aceptar.
///
/// # LA URL DE PRODUCCION VA ARRIBA DEL TODO
///
/// Porque es el dato que decide si lo que la sesion reporte SIRVE: apuntando al
/// sitio equivocado, un informe impecable no dice nada de la produccion del
/// usuario. Va antes que la rama y que el repo por eso.
///
/// Y RECORTADA POR EL MEDIO (`clip_middle`), como la url del Pull Request en el
/// cuadro de `p`: lo que distingue dos entornos suele estar AL FINAL
/// (`…/staging` contra `…/prod`), asi que un recorte por la cola dibujaria dos
/// urls identicas.
///
/// # LA RUTA DEL PROMPT, EN SU PROPIA FILA
///
/// Mismo patron que en los cuadros de `w` y `p`, por lo mismo: es donde va a
/// quedar escrito lo que la sesion hara, y su unica via de entrada si el pane no
/// llega a abrirse. Se le da el ancho ENTERO del interior y se recorta por el
/// medio, que es donde vive lo que distingue un prompt de otro.
fn draw_prod_check_confirm(f: &mut Frame, area: Rect, c: &ProdCheck) {
    let a = centered(area, 78, PROD_CHECK_CONFIRM_HEIGHT);
    f.render_widget(Clear, a);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        // AMARILLO como el de `p` y no rojo: no destruye nada. Es la familia de
        // color de la marca `⚑` que esto acaba poniendo en la tarjeta.
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            // "Check … in production", y READ ONLY en el titulo: es lo primero que
            // se lee, y aqui la propiedad que define la accion es que solo mira.
            format!(" Check {} in production? (read only) ", c.story_key),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            format!(" {} ", PROD_CHECK_CONFIRM_KEYS),
            Style::default().fg(DIM),
        ));
    let inner = block.inner(a);
    f.render_widget(block, a);

    let label =
        |t: &str| Span::styled(format!("{:<w$}", t, w = CONFIRM_LABEL), Style::default().fg(FAINT));
    // El presupuesto sale del ancho QUE HAY y no de una constante para 80
    // columnas: el ancho del cuadro es un PORCENTAJE. Mismo criterio que en los
    // otros cuadros.
    let budget = confirm_value_for(inner.width);
    let value = |t: String| Span::styled(clip_value(&t, budget), Style::default().fg(TEXT));
    let full = inner.width as usize;

    // LA URL, con su ausencia DICHA en vez de omitida. Una fila que desapareciera
    // dejaria un cuadro que parece completo, y el usuario aceptaria sin saber que
    // la sesion no tiene sitio al que mirar.
    let (url, url_color) = match &c.prod_url {
        Some(u) => (u.clone(), TEXT),
        None => (PROD_CHECK_NO_URL.to_string(), FAINT),
    };

    let mut lines = vec![
        Line::from(vec![
            label("story"),
            value(format!("{}  {}", c.story_key, c.summary)),
        ]),
        // La frase de "no consta" NO se recorta por el medio: no es un
        // identificador, es una explicacion, y cortarla por el medio la haria
        // ilegible. El brazo se elige con el `Option`, que es donde consta cual de
        // las dos cosas es.
        Line::from(vec![
            label("production"),
            Span::styled(
                match &c.prod_url {
                    Some(_) => clip_middle(&url, budget),
                    None => clip_value(&url, budget),
                },
                Style::default().fg(url_color),
            ),
        ]),
        Line::from(vec![label("deployed"), value(c.branch.clone())]),
        Line::from(vec![
            label("repo"),
            value(c.repo.display().to_string()),
        ]),
        Line::from(""),
        Line::from(Span::styled("writes the prompt to", Style::default().fg(FAINT))),
        Line::from(Span::styled(
            clip_middle(&c.path_display(), full),
            Style::default().fg(Color::Yellow),
        )),
        Line::from(""),
        Line::from(Span::styled(
            clip_value(PROD_CHECK_CLOSING, full),
            Style::default().fg(Color::Yellow),
        )),
    ];

    // EL SOBRANTE SE DICE, igual que en los otros cuadros: por debajo del minimo
    // declarado seguiria cayendose algo por abajo, y lo que se caeria seria justo
    // la frase que dice que ckan no toca produccion.
    let visible = inner.height as usize;
    if lines.len() > visible && visible > 0 {
        let hidden = lines.len() - visible + 1;
        lines.truncate(visible.saturating_sub(1));
        lines.push(Line::from(Span::styled(
            clip_value(
                &format!(
                    "… {} more {} cut off · ckan writes nothing to production",
                    hidden,
                    plural_rows(hidden)
                ),
                full,
            ),
            Style::default().fg(Color::Yellow),
        )));
    }

    // SIN `wrap`, por lo mismo que los otros cuadros.
    f.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// Alto del cuadro de la comprobacion, en porcentaje del area.
///
/// El mismo 45 que los otros tres y por el mismo motivo: la poblacion de filas es
/// FIJA —no crece con la story— y un cuadro mas alto dejaria un hueco que hace
/// pesar menos lo escrito.
const PROD_CHECK_CONFIRM_HEIGHT: u16 = 45;

fn draw_help(f: &mut Frame, area: Rect, app: &App) {
    let a = centered(area, HELP_BOX.0, HELP_BOX.1);
    f.render_widget(Clear, a);
    let text = help_text(&app.source);
    let lines = text.lines().count();
    // El alto real del dibujado de ESTE frame. `app.help_viewport` lo fijo el
    // bucle con el mismo calculo, pero lo que acota lo que se ve es esto.
    let inner_h = Block::default().borders(Borders::ALL).inner(a).height;
    // EL OFFSET SE ACOTA TAMBIEN AQUI, y no solo en `app.rs`. No es redundante:
    // el terminal puede haber crecido DESPUES de desplazar —y entonces el offset
    // guardado dejaria la ultima parte del texto arriba y filas vacias debajo—.
    // Es *volver a mirar* en vez de fiarse de un numero que alguien puso antes.
    let max = (lines as u16).saturating_sub(inner_h);
    let scroll = app.help_scroll.min(max);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .title(Span::styled(
            " help ",
            Style::default().add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " [esc] close ",
            Style::default().fg(DIM),
        ))
        // EL INDICADOR, a la derecha del pie: sin el, el usuario no sabe que hay
        // mas texto debajo — que es el defecto original con otro tamaño.
        .title_bottom(
            Line::from(Span::styled(
                help_position(scroll, inner_h, lines),
                Style::default().fg(DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(a);
    f.render_widget(block, a);

    // SCROLL Y NO RECORTE NI PAGINACION. Recortar pierde informacion, que es el
    // mismo defecto con otro nombre; paginar añade un modo con estado propio.
    // `Paragraph::scroll` desplaza por LINEAS DE CONTENIDO, y por eso este
    // parrafo NO lleva `wrap`: con wrap, una linea larga ocuparia dos filas y el
    // conteo que acota el scroll dejaria de coincidir con lo dibujado.
    f.render_widget(Paragraph::new(text).scroll((scroll, 0)), inner);
}

/// Ayuda del tablero de sesiones de tmux.
const TMUX_HELP: &str = "\
 NAVIGATE
   ←  →        move between cards; at the edge of a section
               it switches column (TODO / IN PROGRESS / WAITING)
   ↑  ↓        move up/down within the card column
   enter       jump to the pane (IN PROGRESS / WAITING)

   On a wide screen each section lays its cards out in two
   sub-columns. ←→ steps between them and only jumps to the
   next section once you are at the outer edge.

   When there are more swimlanes than fit on screen the
   board scrolls to keep the selected card in view, so you
   can run more agents than fit in the terminal height.
   A column with more cards than fit scrolls the same way.
   A ▲/▼ more marker shows when content is off-screen,
   in both cases.

 ORGANIZE
   1 … 9       move the card to the swimlane in that position
   R           rename the swimlane of the selection
   shift+J     move the whole swimlane down one position
   shift+K     move it up (also shift+↓ / shift+↑)

   Keys 1-9 go by POSITION: 1 is always the top
   swimlane. When you reorder, the numbers are
   reassigned on their own so they keep matching what
   you see.

 PROMPTS (TODO column)
   n           new prompt (full screen editor)
   e           edit the selected prompt
   d           delete the selected prompt
   y           copy to the clipboard
   s           type the prompt into a pane and jump there.
               It asks which pane and does NOT send Enter:
               you land on the pane with the text in place,
               review it and press Enter to run it.

 PANES
   e           edit the note: what you do / what you expect
   c           toggle continuous mode on the session

   Continuous mode (⟳ cont): whenever the session stops and
   waits for you, ckan types 'continua' + Enter for you, so it
   keeps going unattended. It asks Claude to signal when it is
   truly finished by writing a file under state/ckan/signals/;
   ckan reads it on the next refresh and switches the mode off
   on its own. Toggle it off any time with c.

   The session can also stop because it needs something from
   you (a credential, a decision, an interactive command). It
   signals that the same way, and ckan turns the mode off and
   flags the card with ⚑ needs you, since typing 'continua'
   again would not unblock anything. Go read what it is asking,
   then press c to hand it back the wheel: turning the mode on
   clears the flag.

   The signal is a file and not the pane title on purpose: the
   title is rewritten by Claude on every spinner frame, so a
   mark left there is gone in well under a second and ckan,
   polling every couple of seconds, never saw it.

 OTHER
   r           refresh now
   ?           open this page
   q           quit

   This page is longer than the box: j / k scroll it, and
   the indicator at the bottom right says where you are.

 NOTES
   The state (working / waiting for you) is detected from the
   title Claude Code writes in the pane. If a future version
   changes that format, the classification breaks: the pattern
   is isolated in src/tmux.rs.

   Times are counted from when the board starts: tmux does not
   record since when a pane has been in its state, so on open
   they all start at zero.";

#[cfg(test)]
mod tests {
    use super::*;

    /// Un directorio de estado VACIO para los `App` que se construyan aqui.
    ///
    /// Estos tests solo DIBUJAN y no llegan a escribir, pero `App::empty` lee el
    /// board al construirse: sin esto leerian el del usuario que ejecuta
    /// `cargo test` y mediria cada vez una cosa distinta segun lo que hubiera
    /// dentro.
    ///
    /// Es UNO solo y compartido, a diferencia del `scratch_state()` de `app.rs`,
    /// que da uno por test: alli hace falta porque cada test ESCRIBE y dos en
    /// paralelo se pisarian el fichero. Aqui nadie escribe nunca, asi que el
    /// directorio esta siempre vacio y compartirlo no acopla a nadie.
    ///
    /// Ni siquiera se crea: leer un board que no existe da el board por defecto,
    /// que es lo que estos tests quieren, y `StateDir::file()` ya no crea nada al
    /// componer la ruta (ver `StateDir::ensure_dir`). Mientras si lo hacia, esta
    /// funcion dejaba un `ckan-ui-tests/ckan/` en el temporal en cada pasada
    /// justo debajo del comentario que afirmaba que aqui nadie escribe.
    fn scratch_state() -> crate::store::StateDir {
        // Bajo la raiz del proceso. Sigue siendo COMPARTIDO y sin pid —el nombre
        // no lleva contador— porque estos tests no escriben dentro; lo que cambia
        // es que ahora cuelga de algo que el arranque siguiente barre.
        crate::store::StateDir::at(crate::testtmp::root().join("ui-tests"))
    }

    /// Un repo git DE VERDAD y con la ruta LARGA, para los tests que atraviesan
    /// `start_selected`: ese camino comprueba que el repo lo sea, asi que un
    /// directorio inventado corta antes de llegar a la confirmacion y el test
    /// mediria el fixture en vez del cuadro. `None` si no hay git, para que la
    /// suite siga corriendo donde no lo haya — como hacen los de `app.rs`.
    /// Ademas deja un WORKTREE HERMANO en la ruta que `path_for_slug` calcula y
    /// en una rama DISTINTA de la nominal: es lo que hace que la confirmacion
    /// pinte la fila `(existing worktree, not ...)`, que es una de las que el peor
    /// caso real necesita. Sin ella el cuadro sale una fila mas corto y el test
    /// mediria un caso mas facil que el que el usuario tiene.
    /// Devuelve el guarda ADEMAS de la ruta: el worktree hermano cuelga del
    /// mismo directorio, asi que soltarlo aqui borraria el fixture antes de que
    /// el test lo mire. El llamante solo tiene que mantenerlo vivo.
    fn a_deep_scratch_repo(
        name: &str,
        slug: &str,
    ) -> Option<(std::path::PathBuf, crate::testtmp::Scratch)> {
        let scratch = crate::testtmp::Scratch::new("ui-repos");
        let root = scratch
            .join(name)
            .join("work/proyectos/muy/larga")
            .join("revolucionmusic.com");
        std::fs::create_dir_all(&root).ok()?;
        let git = |dir: &std::path::Path, args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git(&root, &["init", "-q", "-b", "main"]) {
            return None;
        }
        // Un commit: `git worktree add` necesita algo a lo que apuntar.
        std::fs::write(root.join("README.md"), "hi").ok()?;
        if !git(&root, &["config", "user.email", "t@t.t"])
            || !git(&root, &["config", "user.name", "t"])
            || !git(&root, &["add", "-A"])
            || !git(&root, &["commit", "-qm", "init"])
        {
            return None;
        }
        let wt = crate::worktree::path_for_slug(&root, slug);
        if !git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/otra-rama-distinta",
                &wt.to_string_lossy(),
            ],
        ) {
            return None;
        }
        Some((root, scratch))
    }

    /// Lo que la pista ocupa EN COLUMNAS de terminal, que es la unidad en la que
    /// se mide la seccion. Contar caracteres coincide hoy porque el texto es
    /// ASCII mas `·`, pero traducirlo con un caracter CJK (2 columnas) dejaria
    /// el test verde mientras la pista se corta en pantalla. `Span::width` es la
    /// misma medida que usa ratatui al dibujar.
    fn columns(text: &str) -> usize {
        Span::raw(text).width()
    }

    /// La pista de la tarjeta huerfana tiene que caber ENTERA en la seccion mas
    /// estrecha que dibujamos. Es la prueba que faltaba: el parrafo que la ayuda
    /// dedicaba a este mismo estado se truncaba a 80x24 y a 100x30, asi que no
    /// existia para quien mas probable era que se topase con el.
    #[test]
    fn the_orphan_hint_fits_in_the_narrowest_section() {
        let hint: String = format!("{}{}{}", ORPHAN_MARK, ORPHAN_KEY, ORPHAN_TAIL);
        // 2 columnas se las come la barra lateral de la tarjeta y su espacio.
        let budget = NARROWEST_SECTION - 2;
        assert!(
            columns(&hint) <= budget,
            "la pista mide {} columnas y solo caben {}",
            columns(&hint),
            budget
        );
    }

    /// La marca de la sesion que aun no ha pintado estado sale en el MISMO sitio
    /// que la pista huerfana, asi que tiene el mismo presupuesto.
    #[test]
    fn the_silent_session_mark_fits_in_the_narrowest_section() {
        let budget = NARROWEST_SECTION - 2;
        assert!(
            columns(SILENT_MARK) <= budget,
            "la marca mide {} columnas y solo caben {}",
            columns(SILENT_MARK),
            budget
        );
    }

    /// La marca de `Silent` no puede afirmar que la sesion arranca.
    ///
    /// `Silent` significa exactamente "el pane existe y su titulo no lleva
    /// marca". Arrancar es la causa comun, no la unica: un pane que perdio la
    /// marca, o uno donde el usuario salio de Claude a la shell, se queda en
    /// este caso para siempre, y "session starting" lo estaria anunciando como
    /// recien nacido indefinidamente.
    #[test]
    fn the_silent_mark_claims_existence_and_nothing_more() {
        assert!(
            !SILENT_MARK.contains("starting"),
            "la marca de Silent afirma que arranca, y eso no se sabe: {}",
            SILENT_MARK
        );
    }

    /// Sonda de control de las dos pruebas anteriores: si la medida no estuviera
    /// mirando, un texto que no cabe tambien pasaria. Va con caracteres CJK a
    /// proposito, porque distingue las dos medidas: son 19 caracteres, que SI
    /// caben en el presupuesto, y 35 columnas, que no. Contando caracteres esta
    /// sonda pasaria por buena una pista que en pantalla se corta.
    #[test]
    fn the_width_check_rejects_a_hint_that_does_not_fit() {
        let too_long = "· 没有面板按下s重新启动这个故事任务";
        assert!(too_long.chars().count() <= NARROWEST_SECTION - 2);
        assert!(columns(too_long) > NARROWEST_SECTION - 2);
    }

    /// El ancho de la seccion mas estrecha no es un numero inventado: sale de la
    /// misma cadena de `Layout` que usa el dibujado, a 80 columnas.
    #[test]
    fn the_narrowest_section_is_what_the_layout_really_gives_at_80_columns() {
        let inner_lane = 80u16 - 2 - 2;
        let sec = col_areas(Rect {
            x: 0,
            y: 0,
            width: inner_lane,
            height: 1,
        });
        let narrowest = sec.iter().map(|r| r.width).min().unwrap_or(0);
        assert_eq!(narrowest as usize, NARROWEST_SECTION);
    }

    /// `MORE_W` dice ser lo que ocupa la marca, y de el dependen los DOS scrolls
    /// para colocarla pegada al borde derecho. Se mide con `Span::width`, que es
    /// lo que ratatui usa al dibujar, y no a ojo: `▲` es de anchura ambigua, asi
    /// que parece de dos columnas y ratatui lo pinta en una. De ahi salia el 7
    /// anterior. Si alguien cambia el texto y se olvida del ancho, la marca deja
    /// hueco o se sale, y esto lo caza.
    #[test]
    fn the_marker_width_matches_the_marker_text() {
        assert_eq!(columns(MORE_UP), MORE_W as usize);
        assert_eq!(columns(MORE_DOWN), MORE_W as usize);
    }

    // ---- la confirmacion del arranque, DIBUJADA de verdad ----
    //
    // Un texto que no se renderiza no existe: estas pruebas pintan el cuadro
    // sobre un backend de prueba a 80x24 (el tamano minimo) y LEEN la pantalla,
    // en vez de comprobar la cadena que se le pasa al widget.

    /// El cuadro de confirmacion, ya pintado a `w`x`h`, como texto plano.
    fn render_start_confirm(s: &Start, w: u16, h: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut term = ratatui::Terminal::new(backend).expect("terminal de prueba");
        term.draw(|f| draw_start_confirm(f, f.area(), s))
            .expect("debe dibujar");
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Una confirmacion cualquiera, con la descripcion que se le pase.
    fn confirm_with(description: &str, truncated: bool) -> Start {
        Start {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor".into(),
            status: "To Do".into(),
            project_key: "RM".into(),
            prod_url: None,
            repo: std::path::PathBuf::from("/home/me/revolucionmusic.com"),
            worktree_path: std::path::PathBuf::from("/home/me/revolucionmusic.com-rm-9"),
            branch: "feat/rm-9".into(),
            nominal_branch: "feat/rm-9".into(),
            target: "In Dev / In Development / In Progress".into(),
            attachments: Vec::new(),
            description: description.into(),
            description_truncated: truncated,
            comments: Vec::new(),
            // Estas confirmaciones miden la descripcion, no el Pull Request: sin
            // PR registrado el cuadro queda como estaba antes de que la fila
            // existiera, que es justo lo que esos tests dan por supuesto.
            pr_effect: crate::app::PrEffect::None,
        }
    }

    /// EL PEOR CASO REAL, y no el cuadro mas vacio.
    ///
    /// Es el que tiro la fila del Pull Request fuera de la pantalla: descripcion
    /// larga y truncada, TRES adjuntos con uno NO-IMAGEN —una story de Jira con un
    /// PDF de requisitos adjunto es lo normal, y basta uno para gastar dos filas
    /// entre `images` y su `skipped:`—, ruta de worktree larga y rama distinta de
    /// la nominal. Cada uno de esos cuatro es corriente por separado.
    ///
    /// Las pruebas de la fila del PR usaban `confirm_with("", false)`: descripcion
    /// vacia, cero adjuntos, rama nominal y ruta corta. Probaban que la linea se
    /// pinta EN EL CUADRO MAS VACIO POSIBLE, que es justo donde el defecto no
    /// estaba. Un test que mide el caso mas vacio no cubre el real.
    fn confirm_worst_case() -> Start {
        Start {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor cuando cambia de pista".into(),
            status: "To Do".into(),
            project_key: "RM".into(),
            prod_url: None,
            repo: std::path::PathBuf::from("/home/me/revolucionmusic.com"),
            worktree_path: std::path::PathBuf::from(
                "/home/me/work/proyectos/revolucionmusic.com-rm-9",
            ),
            branch: "feat/otra-rama-distinta".into(),
            nominal_branch: "feat/rm-9".into(),
            target: "In Dev / In Development / In Progress".into(),
            attachments: vec![
                crate::jira::Attachment {
                    filename: "requisitos-del-reproductor.pdf".into(),
                    mime_type: "application/pdf".into(),
                    size: 1000,
                    content_url: "https://x/attachment/content/1".into(),
                },
                crate::jira::Attachment {
                    filename: "shot.png".into(),
                    mime_type: "image/png".into(),
                    size: 100,
                    content_url: "https://x/attachment/content/2".into(),
                },
                crate::jira::Attachment {
                    filename: "otra.png".into(),
                    mime_type: "image/png".into(),
                    size: 100,
                    content_url: "https://x/attachment/content/3".into(),
                },
            ],
            description: "linea\n".repeat(900),
            description_truncated: true,
            comments: Vec::new(),
            pr_effect: crate::app::PrEffect::Dropped,
        }
    }

    #[test]
    fn the_confirmation_announces_the_line_count_at_80x24() {
        // El criterio de aceptacion: la confirmacion dice cuantas LINEAS trae la
        // descripcion ANTES de aceptar, y se ve en la pantalla del usuario mas
        // estrecha que soportamos.
        let s = confirm_with("uno\ndos\ntres\ncuatro", false);
        let screen = render_start_confirm(&s, 80, 24);
        assert!(screen.contains("description"), "{}", screen);
        assert!(screen.contains("4 lines"), "{}", screen);
    }

    #[test]
    fn the_confirmation_says_none_when_there_is_no_description() {
        // El caso MAS COMUN en Jira, y justo cuando el usuario querra saber que
        // la sesion arranca sin contexto escrito, mientras aun puede cancelar.
        let screen = render_start_confirm(&confirm_with("", false), 80, 24);
        assert!(screen.contains("description"), "{}", screen);
        assert!(screen.contains("none"), "{}", screen);
        // Y NO puede anunciar lineas que no hay.
        assert!(!screen.contains("lines"), "{}", screen);
    }

    /// El peor caso REAL con `n` adjuntos NO-IMAGEN, para barrer la unica
    /// poblacion del cuadro que no tiene cota superior.
    ///
    /// `confirm_worst_case()` fija tres adjuntos, o sea que FIJA esa poblacion: un
    /// test que fija una poblacion sin cota no cubre el caso real, y aqui el caso
    /// real es una story de Jira con un puñado de PDFs, que es de lo mas corriente.
    fn confirm_with_attachments(n: usize) -> Start {
        let mut s = confirm_worst_case();
        s.attachments = (0..n)
            .map(|i| crate::jira::Attachment {
                // Nombre largo A PROPOSITO: es el campo de longitud libre de la
                // fila `skipped:` y lo que la hacia gastar dos filas con wrap.
                filename: format!("requisitos-del-reproductor-{}.pdf", i),
                mime_type: "application/pdf".into(),
                size: 1000,
                content_url: format!("https://x/attachment/content/{}", i),
            })
            .collect();
        s
    }

    #[test]
    fn the_pull_request_warning_survives_any_number_of_attachments() {
        // EL BLOQUEANTE B2. El aviso del Pull Request es el efecto IRREVERSIBLE del
        // comando y era la PENULTIMA fila, o sea lo primero que se caia cuando el
        // cuadro se llenaba. `skipped` NO TIENE TOPE —`MAX_IMAGES` solo limita las
        // que SI se bajan—, asi que bastaban seis adjuntos para tirarlo fuera.
        // MEDIDO antes del arreglo, a 80x24:
        //
        //   pdfs=4 -> aviso SI, sobrante no
        //   pdfs=5 -> aviso SI, sobrante si
        //   pdfs=6 -> aviso NO           <- el unico efecto irreversible, perdido
        //
        // Y por la otra puerta igual: 14 capturas legitimas (cupo 10) dan 4 filas
        // `skipped: … over the limit` y el mismo resultado.
        //
        // SE BARRE `n` HASTA EL TOPE en vez de fijar uno: la poblacion `skipped` es
        // la unica del cuadro sin cota superior, y un test que la fija mide un
        // punto en vez de la clase. 40 es muy por encima de cualquier story real y
        // del cupo de imagenes.
        for n in 0..=40usize {
            let screen = render_start_confirm(&confirm_with_attachments(n), 80, 24);
            assert!(
                screen.contains("pull request"),
                "con {} adjuntos el aviso del PR desaparecio a 80x24:\n{}",
                n,
                screen
            );
            // Y DICE QUE PASA CON EL, no solo que lo hay: media noticia no avisa de
            // nada.
            assert!(
                screen.contains("stays open on GitHub"),
                "con {} adjuntos el aviso se quedo a medias:\n{}",
                n,
                screen
            );
        }
        // LA OTRA PUERTA: capturas LEGITIMAS que se pasan del cupo de imagenes.
        // Es la misma poblacion `skipped` por otro camino, y el motivo cambia, asi
        // que se mide aparte.
        for n in [11usize, 14, 25, 40] {
            let mut s = confirm_worst_case();
            s.attachments = (0..n)
                .map(|i| crate::jira::Attachment {
                    filename: format!("captura-de-pantalla-{}.png", i),
                    mime_type: "image/png".into(),
                    size: 100,
                    content_url: format!("https://x/attachment/content/{}", i),
                })
                .collect();
            let screen = render_start_confirm(&s, 80, 24);
            assert!(
                screen.contains("pull request") && screen.contains("stays open on GitHub"),
                "con {} capturas, de las que solo se bajan las del cupo, el aviso del PR desaparecio:\n{}",
                n,
                screen
            );
        }
    }

    #[test]
    fn the_pull_request_warning_survives_the_path_that_really_produces_it() {
        // M1 POR EL CAMINO QUE LO PRODUCE, no con el `Start` escrito a mano. Una
        // sonda que construye el estado a mano prueba el DIBUJADO y no el camino:
        // los demas tests de esta fila fabrican el `Start`, asi que si
        // `start_selected` dejara de calcular `pr_effect` —o lo calculara mal— se
        // quedarian todos verdes mientras el usuario no ve el aviso.
        //
        // Aqui la story sale de un tablero, la marca de publicada se pone en el
        // store, se PULSA `s` de verdad y se pinta lo que la confirmacion enseno,
        // a 80x24 y con el caso real: descripcion larga, tres adjuntos con un PDF,
        // un summary largo, una ruta larga y un worktree ya existente en otra rama.
        //
        // Lo que mide es LA CADENA, no el margen de alto: por este camino el `card`
        // sale del estado real de la story (una linea corta) en vez de la lista de
        // tres estados destino, asi que el cuadro pide 9 filas y no las 11 del peor
        // caso. El margen lo guarda
        // `the_confirm_interior_is_what_the_layout_really_gives_at_80x24`, que
        // dibuja el peor caso a un alto de sobra y cuenta lo que PIDE. Los dos hacen
        // falta: aquel mide el presupuesto, este mide que el dato llegue.
        use crate::app::Jira;
        use crate::jira::{Attachment, Story};
        use crate::jira_board::{JiraBoard, ProjectLane};
        let attach = |name: &str, mime: &str| Attachment {
            filename: name.into(),
            mime_type: mime.into(),
            size: 1000,
            content_url: "https://x/attachment/content/1".into(),
        };
        let board = JiraBoard {
            lanes: vec![ProjectLane::new(
                "RM".into(),
                "revolucionmusic".into(),
                // `PROJECT-1234`, la clave mas ancha del usuario real.
                vec![Story {
                    key: "PROJECT-1234".into(),
                    summary: "Arreglar el reproductor cuando cambia de pista".into(),
                    status: "In Progress".into(),
                    status_category: "indeterminate".into(),
                    attachments: vec![
                        attach("requisitos-del-reproductor.pdf", "application/pdf"),
                        attach("shot.png", "image/png"),
                        attach("otra.png", "image/png"),
                    ],
                    description: "linea\n".repeat(900),
                    description_truncated: true,
                    comments: Vec::new(),
                }],
            )],
        };
        let mut a = App::empty(scratch_state(), Source::Jira(Jira {
            board,
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: std::collections::HashMap::new(),
            prod_urls: std::collections::HashMap::new(),
            mappings: Vec::new(),
            assignments: crate::store::Assignments::default(),
            gh: crate::github::Gh::unusable(),
        }));
        // El repo tiene que ser un git DE VERDAD: `start_selected` lo comprueba, y
        // un directorio inventado corta el camino antes de la confirmacion — que
        // es justo la trampa del fixture que ya ha caido seis veces. Con la ruta
        // LARGA, que es la que hace que el valor se recorte.
        let Some((repo, _scratch)) = a_deep_scratch_repo("m1-real-path", "project-1234") else {
            return;
        };
        if let Source::Jira(j) = &mut a.source {
            j.repos.insert("RM".to_string(), repo.clone());
        }
        // LA MARCA DE PUBLICADA: es lo que hace que `pr_effect` valga `Dropped`, o
        // sea lo que tiene que acabar pintando la fila del Pull Request.
        a.store.set_published(
            "PROJECT-1234",
            &repo.to_string_lossy(),
            "feat/otra-rama-distinta",
            None,
        );
        a.col = Col::InProgress;
        a.row = 0;
        // SE PULSA LA TECLA. Si el usuario pulsa una tecla, el test pulsa la tecla.
        a.start_selected();
        let Mode::StartConfirm(s) = &a.mode else {
            panic!("`s` no abrio la confirmacion: {:?}", a.status);
        };
        // SONDA DE CONTROL: si el camino no hubiera visto la marca de publicada,
        // no habria fila que pintar y el assert de abajo pasaria por vacio.
        assert!(
            matches!(s.pr_effect, crate::app::PrEffect::Dropped),
            "el camino no calculo el efecto sobre el Pull Request: {:?}",
            s.pr_effect
        );
        // Y SONDA DE QUE EL CASO ES EL PEOR: la rama del worktree que ya existe
        // tiene que salir DISTINTA de la nominal, que es la fila de mas que el
        // peor caso trae. Sin esto el fixture seria mas facil que el del usuario y
        // el test se creeria a salvo con un cuadro mas bajo.
        assert_ne!(
            s.branch, s.nominal_branch,
            "el fixture no reprodujo la rama distinta: {:?}",
            s.branch
        );
        let screen = render_start_confirm(s, 80, 24);
        assert!(
            screen.contains("pull request"),
            "el aviso del Pull Request no llego a la pantalla por el camino real:\n{}",
            screen
        );
        assert!(
            screen.contains("stops watching it"),
            "el aviso no dice QUE PASA con el:\n{}",
            screen
        );
        // Y a 80x24 el peor caso CABE: nada se cae por abajo.
        assert!(!screen.contains("cut off"), "no cabe a 80x24:\n{}", screen);
    }

    #[test]
    fn the_confirmation_warns_that_starting_abandons_an_open_pull_request() {
        // EL MAYOR M3, EN PANTALLA y al tamaño del usuario. El efecto de mayor
        // consecuencia de `s` —soltar un Pull Request abierto y dejar de
        // vigilarlo— era el UNICO que pasaba en silencio, mientras el cuadro si
        // avisaba de matices menores. Un texto que no se renderiza no existe.
        //
        // CON EL CASO REAL (`confirm_worst_case`) y no con el cuadro vacio: con
        // este mismo fixture, la version anterior del cuadro no pintaba `pull
        // request` NI UNA VEZ —la fila se anade la penultima y el desbordamiento se
        // la comia sin marca—, mientras el test del cuadro vacio seguia verde.
        let s = confirm_worst_case();
        let screen = render_start_confirm(&s, 80, 24);
        assert!(screen.contains("pull request"), "{}", screen);
        // Dice QUE LE PASA, no solo que lo hay: "pull request open" a secas
        // dejaria al usuario suponiendo cual de las dos cosas ocurre.
        assert!(
            screen.contains("stays open") && screen.contains("stops watching"),
            "tiene que decir que el PR se queda abierto y ckan deja de mirarlo: {}",
            screen
        );
    }

    #[test]
    fn the_confirmation_says_when_starting_keeps_the_pull_request_instead() {
        // LA SONDA DE CONTROL: son DOS poblaciones y el cuadro tiene que
        // distinguirlas. Sobre una story cuyo polling se paro, `s` es justo lo que
        // ckan le dijo que hiciera y NO abandona nada — anunciar ahi el aviso de
        // arriba seria un aviso que miente, que es peor que ninguno.
        //
        // Tambien con el caso REAL: las dos poblaciones se pintan por el mismo
        // camino y las dos se caian del cuadro por igual.
        let mut s = confirm_worst_case();
        s.pr_effect = crate::app::PrEffect::Resumed;
        let screen = render_start_confirm(&s, 80, 24);
        assert!(screen.contains("pull request"), "{}", screen);
        assert!(screen.contains("kept"), "{}", screen);
        assert!(
            !screen.contains("stops watching"),
            "esta poblacion no pierde nada: {}",
            screen
        );
    }

    #[test]
    fn the_worst_case_still_shows_everything_that_has_consequences() {
        // El aviso del PR no puede volver por haberse comido otra cosa: en el
        // mismo caso real tienen que seguir viendose las filas que dicen que va a
        // pasar. Es la sonda que impide "arreglar" M1 tirando la fila de al lado.
        let screen = render_start_confirm(&confirm_worst_case(), 80, 24);
        for needle in [
            "worktree",
            "branch",
            "card",
            "description",
            "images",
            "skipped:",
            "pull request",
            "[y] start",
        ] {
            assert!(screen.contains(needle), "falta {:?} en:\n{}", needle, screen);
        }
        // Y el aviso de que se ha recortado NO sale: a 80x24 el peor caso CABE.
        // Si saliera, es que el presupuesto se volvio a quedar corto.
        assert!(
            !screen.contains("cut off"),
            "el peor caso real ya no cabe a 80x24:\n{}",
            screen
        );
    }

    #[test]
    fn a_value_that_does_not_fit_is_cut_with_a_mark_and_not_in_silence() {
        // Un descarte silencioso es peor que no hacer nada, tambien en el dibujado.
        // La ruta larga del caso real no cabe en las 60 columnas del interior, asi
        // que se recorta — y el recorte SE VE.
        let screen = render_start_confirm(&confirm_worst_case(), 80, 24);
        let row = screen
            .lines()
            .find(|l| l.contains("worktree "))
            .unwrap_or_else(|| panic!("no se pinto la fila:\n{}", screen));
        assert!(row.contains('…'), "el recorte no se marca: {:?}", row);
    }

    #[test]
    fn nothing_is_dropped_off_the_bottom_without_saying_so() {
        // La sonda de control del aviso anterior: a una altura en la que el caso
        // real NO cabe, el cuadro tiene que DECIR cuantas filas se quedan fuera en
        // vez de tragarselas. Antes de esto no habia ninguna marca y era imposible
        // saber desde la pantalla que faltaba algo.
        let screen = render_start_confirm(&confirm_worst_case(), 80, 10);
        assert!(screen.contains("cut off"), "{}", screen);
        // Y DICE ALGO CIERTO. El consejo anterior —"make the terminal taller"— era
        // FALSO y ademas EMPEORABA la situacion: ver la medida de la no-monotonia
        // en `the_confirm_interior_is_not_monotonic_in_the_terminal_height`.
        assert!(
            !screen.contains("make the terminal taller"),
            "el consejo falso volvio: agrandar la terminal puede quitar sitio:\n{}",
            screen
        );
        // La salida que SI lleva a los datos completos, y que no depende de ningun
        // redondeo del layout.
        assert!(
            screen.contains("the full story is on the Jira card"),
            "el aviso tiene que decir DONDE esta lo que falta: {}",
            screen
        );
    }

    #[test]
    fn the_confirm_interior_is_not_monotonic_in_the_terminal_height() {
        // EL MAYOR M1, MEDIDO CONTRA EL RATATUI DE VERDAD y no contra un modelo.
        //
        // `centered()` reparte por PORCENTAJES, y el redondeo de `Layout` NO es
        // monotono: una terminal MAS ALTA puede dar MENOS filas de interior. Dos
        // modelos aritmeticos del reparto daban monotonia y la sonda con ratatui
        // real la desmintio — por eso esto se MIDE aqui y no se razona.
        //
        // Lo que el test protege es el TEXTO: mientras esta funcion no sea
        // monotona, ningun aviso del cuadro puede decirle al usuario que agrande la
        // terminal. Si algun dia `centered` pasara a repartir por filas y esto se
        // volviera monotono, este test fallaria y ENTONCES —y solo entonces— el
        // consejo podria volver.
        let interior = |h: u16| {
            let a = centered(Rect::new(0, 0, 80, h), 78, CONFIRM_HEIGHT);
            Block::default().borders(Borders::ALL).inner(a).height
        };
        // MEDIDO de 20 a 30 filas, que es el rango en el que vive el usuario:
        //
        //   20:12  21:13  22:14  23:15  24:14  25:15  26:16
        //   27:17  28:18  29:19  30:19
        //
        // El escalon de 23 a 24 PIERDE una fila, y cae justo en 24, el minimo
        // declarado: el usuario a 23 veia el aviso, obedecia y perdia la fila del
        // Pull Request.
        let drops: Vec<(u16, u16, u16)> = (20u16..30)
            .filter_map(|h| {
                let (a, b) = (interior(h), interior(h + 1));
                (b < a).then_some((h, a, b))
            })
            .collect();
        assert!(
            !drops.is_empty(),
            "si el reparto ya fuera monotono, el consejo `make the terminal taller` \
             podria volver y este test sobraria: {:?}",
            (20u16..=30).map(interior).collect::<Vec<_>>()
        );
        // Y EL PUNTO CONCRETO que el auditor midio en la TUI real (80x23 se ve,
        // 80x24 no), escrito para que se vea de que numero se habla.
        assert!(
            interior(24) < interior(23),
            "el escalon de 23->24 era el peor y cae en el minimo declarado: {} vs {}",
            interior(23),
            interior(24)
        );
    }

    #[test]
    fn the_whole_confirmation_still_fits_with_any_number_of_attachments() {
        // LA OTRA MITAD DE B2, y lo que hace que `SKIPPED_ROWS` sea codigo con
        // efecto y no adorno.
        //
        // Mover las filas `skipped:` detras del aviso salva el aviso, pero SOLO
        // cambia a quien le toca caerse: sin cota, 40 adjuntos son 40 filas y el
        // cuadro sigue pidiendo mas alto del que hay. MEDIDO con el tope quitado, a
        // 80x24 y 40 adjuntos: la frase de cierre DESAPARECE y salta `… 38 more
        // rows cut off`.
        //
        // Con la cota el cuadro tiene ALTO ACOTADO pase lo que pase, que es lo que
        // permite que el aviso del PR no dependa del alto (M1). Se barre `n` en vez
        // de fijarlo, por lo mismo que el test de al lado.
        for n in 0..=40usize {
            let screen = render_start_confirm(&confirm_with_attachments(n), 80, 24);
            // NADA SE CAE POR ABAJO: si el aviso del sobrante aparece, es que el
            // cuadro pidio mas filas de las que hay.
            assert!(
                !screen.contains("cut off"),
                "con {} adjuntos el cuadro ya no cabe a 80x24:\n{}",
                n,
                screen
            );
            // Y LA FRASE DE CIERRE, entera: dice donde se abre la sesion y donde se
            // queda el foco, que es lo que el usuario no puede adivinar.
            assert!(
                screen.contains(CONFIRM_CLOSING),
                "con {} adjuntos la frase de cierre se perdio:\n{}",
                n,
                screen
            );
        }
        // Y LO QUE SE AGRUPA SE DICE, con su recuento: un descarte silencioso es
        // peor que no hacer nada, y aqui lo que se pierde son los NOMBRES, no el
        // hecho de que no se bajan.
        let screen = render_start_confirm(&confirm_with_attachments(14), 80, 24);
        assert!(
            screen.contains("11 more attachments not downloaded"),
            "el sobrante agrupado tiene que decir CUANTOS:\n{}",
            screen
        );
        // Singular incluido: `SKIPPED_ROWS + 1` deja exactamente uno agrupado.
        let one = render_start_confirm(&confirm_with_attachments(SKIPPED_ROWS + 1), 80, 24);
        assert!(
            one.contains("1 more attachment not downloaded"),
            "el singular de la fila agrupada:\n{}",
            one
        );
        // SONDA DE CONTROL: por debajo del tope NO se agrupa nada, y cada fichero
        // se sigue nombrando. Si se agrupara siempre, el caso corriente —una story
        // con un PDF— perderia el nombre del fichero, que es el defecto al reves.
        let few = render_start_confirm(&confirm_with_attachments(SKIPPED_ROWS), 80, 24);
        assert!(
            !few.contains("more attachment"),
            "con {} adjuntos no hay nada que agrupar:\n{}",
            SKIPPED_ROWS,
            few
        );
        assert!(
            few.contains("requisitos-del-reproductor-2.pdf"),
            "el nombre del fichero tiene que seguir estando en el caso corriente:\n{}",
            few
        );
    }

    #[test]
    fn nothing_is_cut_by_the_side_border_without_saying_so_either() {
        // EL MAYOR M3. `CONFIRM_VALUE` es una constante calculada para 80 columnas,
        // pero el ancho del cuadro es un PORCENTAJE: por debajo de 80 el interior
        // es mas estrecho, `clip_value` creia que todo cabia y ratatui cortaba por
        // el borde SIN MARCA. MEDIDO a 60 columnas antes del arreglo:
        //
        //   ║pull request stays open on GitHub, ckan stop║
        //   ║A Claude session opens in that worktree. Foc║
        //
        // Cortes gramaticalmente incompletos y sin `…`. En el eje VERTICAL ya se
        // habia decidido avisar por debajo del minimo; la asimetria no estaba
        // justificada. Un descarte silencioso es peor que no hacer nada, TAMBIEN en
        // el dibujado y en los DOS ejes.
        for w in [50u16, 60, 70, 79] {
            let screen = render_start_confirm(&confirm_worst_case(), w, 24);
            for row in screen.lines() {
                let t = row.trim();
                if !t.starts_with('║') {
                    continue;
                }
                // El contenido de la fila, sin el marco ni el relleno de la derecha.
                let body = t.trim_matches('║').trim_end();
                if body.is_empty() {
                    continue;
                }
                // LO QUE SE MIDE: una fila que llega hasta el borde tiene que llevar
                // marca. Si termina antes del borde es que cupo entera y no hay nada
                // que marcar.
                let interior = columns(t.trim_matches('║'));
                if columns(body) >= interior {
                    assert!(
                        body.ends_with('…'),
                        "a {} columnas esta fila se corto por el borde sin marca: {:?}\n{}",
                        w,
                        body,
                        screen
                    );
                }
            }
        }
        // SONDA DE CONTROL: a 60 columnas TIENE que haber algo recortado. Sin esto,
        // un cuadro que se pintara vacio dejaria el bucle de arriba verde sin haber
        // medido nada.
        let narrow = render_start_confirm(&confirm_worst_case(), 60, 24);
        assert!(
            narrow.contains('…'),
            "sonda: a 60 columnas nada se recorto, este test no esta midiendo:\n{}",
            narrow
        );
        // Y LA FILA DEL PULL REQUEST sigue estando, recortada pero legible: lo que
        // cede es el final del texto, nunca el hecho.
        assert!(
            narrow.contains("stays open on GitHub"),
            "el aviso del PR se perdio por el eje horizontal:\n{}",
            narrow
        );
    }

    #[test]
    fn the_pull_request_warning_no_longer_depends_on_the_height() {
        // LA OTRA MITAD DE M1: mientras el consejo era falso, lo que estaba en juego
        // era JUSTO la fila del Pull Request. Ahora el cuadro tiene ALTO ACOTADO
        // —`SKIPPED_ROWS` le puso cota a la unica poblacion que no la tenia— asi que
        // el aviso sobrevive en TODO el rango, no solo en los altos afortunados.
        //
        // Se barre el alto Y los adjuntos a la vez: son las dos dimensiones que se
        // combinaban para tirarlo fuera, y medir una fijando la otra no cubre el
        // cruce.
        for h in 22u16..=30 {
            for n in [0usize, 3, 6, 14, 40] {
                let screen = render_start_confirm(&confirm_with_attachments(n), 80, h);
                assert!(
                    screen.contains("stays open on GitHub"),
                    "a 80x{} con {} adjuntos el aviso del PR no esta:\n{}",
                    h,
                    n,
                    screen
                );
            }
        }
    }

    #[test]
    fn the_skipped_rows_yield_to_the_pull_request_and_not_at_the_contrary() {
        // EL ORDEN, MEDIDO POR SU EFECTO. Las filas `skipped:` van DETRAS del aviso
        // del Pull Request, y esta es la mitad de B2 que la cota de `SKIPPED_ROWS`
        // NO cubre: con la cota puesta el cuadro cabe entero a 80x24 pase lo que
        // pase, asi que mover las filas delante no rompe NINGUN test del rango
        // soportado — MEDIDO, la suite entera sigue verde con el orden invertido.
        //
        // Donde se nota es cuando el cuadro SI tiene que recortar, que es por
        // debajo del minimo declarado. Ahi el orden decide QUIEN cede, y la regla
        // es que un dato IRREVERSIBLE no cede ante contenido REPETIDO: el aviso
        // dice que un Pull Request se queda abierto y las filas `skipped:` dicen
        // literalmente lo mismo cambiando el nombre del fichero.
        //
        // MEDIDO con las filas DELANTE (la mutacion), a 80 columnas:
        //
        //   h=16 n=3 -> aviso AUSENTE      h=20 n=6 -> aviso AUSENTE
        //
        // y con el orden correcto el aviso esta en los dos. Se mide con recorte
        // ACTIVO a proposito: sin recorte caben las dos cosas y el orden daria
        // igual, que es justo por lo que la suite no lo veia.
        for h in [16u16, 18, 20] {
            for n in [3usize, 4, 6, 14, 40] {
                let screen = render_start_confirm(&confirm_with_attachments(n), 80, h);
                // SONDA DE CONTROL: el cuadro tiene que estar recortando de verdad.
                // Si cupiera entero, este test no estaria midiendo el orden.
                assert!(
                    screen.contains("cut off"),
                    "sonda: a 80x{} con {} adjuntos no hay recorte, el orden no se \
                     esta midiendo:\n{}",
                    h,
                    n,
                    screen
                );
                // LO QUE SE MIDE: lo irreversible sobrevive al recorte.
                assert!(
                    screen.contains("stays open on GitHub"),
                    "a 80x{} con {} adjuntos cedio el aviso del PR en vez de las filas \
                     repetidas:\n{}",
                    h,
                    n,
                    screen
                );
            }
        }
    }

    #[test]
    fn the_closing_sentence_fits_in_one_row_whole() {
        // M4: la frase anterior median 77 columnas para las 60 del interior, hacia
        // wrap y la segunda fila se caia por abajo, dejando "...in that worktree.
        // The". Un recorte que deja la frase gramaticalmente incompleta es peor que
        // uno que corta por el final — asi que no se recorta: se acorto para caber.
        assert!(
            columns(CONFIRM_CLOSING) <= CONFIRM_VALUE + CONFIRM_LABEL,
            "la frase mide {} columnas y el interior son {}",
            columns(CONFIRM_CLOSING),
            CONFIRM_VALUE + CONFIRM_LABEL
        );
        // Y EN PANTALLA, entera, en el peor caso: medir la constante sola no prueba
        // que se pinte.
        let screen = render_start_confirm(&confirm_worst_case(), 80, 24);
        assert!(
            screen.contains(CONFIRM_CLOSING),
            "la frase no se pinto entera:\n{}",
            screen
        );
    }

    #[test]
    fn the_confirm_interior_is_what_the_layout_really_gives_at_80x24() {
        // `CONFIRM_VALUE` se calcula de un 60 escrito a mano. Este test lo mide
        // contra el `centered` de verdad: si alguien cambia el ancho del cuadro, el
        // presupuesto del recorte se descuadraria en silencio y los valores
        // volverian a hacer wrap.
        let area = Rect { x: 0, y: 0, width: 80, height: 24 };
        let a = centered(area, 78, CONFIRM_HEIGHT);
        assert_eq!(
            (a.width as usize).saturating_sub(2),
            CONFIRM_VALUE + CONFIRM_LABEL,
            "el interior del cuadro no es el que `CONFIRM_VALUE` supone"
        );
        // Y EL ALTO TIENE QUE SOBRAR sobre lo que el peor caso real PIDE. Las filas
        // NO se escriben a mano —un numero copiado envejece con la primera fila que
        // alguien anada— y tampoco se cuentan de la pantalla ya pintada, que seria
        // circular: ahi solo se ven las que SOBREVIVIERON al recorte, asi que un
        // cuadro demasiado bajo se mediria a si mismo y siempre cuadraria.
        //
        // Se miden dibujando el mismo caso en un alto de sobra y contando las filas
        // con algo escrito: eso es lo que el cuadro QUIERE pintar.
        let used = {
            let screen = render_start_confirm(&confirm_worst_case(), 80, 60);
            assert!(
                !screen.contains("cut off"),
                "la medida necesita un alto donde NADA se recorte:\n{}",
                screen
            );
            // Desde la PRIMERA fila con texto hasta la ULTIMA, ambas incluidas: las
            // filas EN BLANCO de en medio tambien ocupan alto, y descontarlas
            // mediria menos de lo que el cuadro necesita. Son dos, y son
            // deliberadas: separan la story de los datos y el bloque de la frase de
            // cierre.
            let filled: Vec<usize> = screen
                .lines()
                .enumerate()
                .filter(|(_, l)| {
                    let t = l.trim();
                    // Las del contenido: dentro del marco y con algo escrito. Las
                    // del borde llevan `╔`/`╚`.
                    t.starts_with('║') && !t.trim_matches(['║', ' ']).is_empty()
                })
                .map(|(i, _)| i)
                .collect();
            let first = *filled.first().expect("el cuadro pinta algo");
            let last = *filled.last().expect("el cuadro pinta algo");
            last - first + 1
        };
        let rows = (a.height as usize).saturating_sub(2);
        assert!(
            rows >= used,
            "el cuadro da {} filas y el peor caso real ocupa {}",
            rows,
            used
        );
        // Con MARGEN, y no justo: sin holgura, la primera fila que alguien anada
        // vuelve a tirar el aviso del Pull Request fuera y el defecto reaparece por
        // donde ya entro una vez. El margen se mide, no se supone.
        assert!(
            rows >= used + 1,
            "el cuadro cabe justo ({} filas para {}): sin margen, una fila mas \
             vuelve a tirar el aviso del PR fuera",
            rows,
            used
        );
    }

    #[test]
    fn the_clip_counts_columns_and_not_characters() {
        // Prueba con datos que no sean ASCII: 10 caracteres CJK son 20 columnas.
        // Contando caracteres, esto cabria en 12 y en pantalla se saldria.
        let cjk = "播放器已损坏需要修复它";
        assert!(cjk.chars().count() < 20);
        let cut = clip_value(cjk, 12);
        assert!(
            columns(&cut) <= 12,
            "el recorte mide {} columnas para un tope de 12: {:?}",
            columns(&cut),
            cut
        );
        assert!(cut.ends_with('…'), "sin marca: {:?}", cut);
        // Y lo que cabe NO se toca: un `…` sin motivo seria ruido.
        assert_eq!(clip_value("corto", 12), "corto");
    }

    #[test]
    fn the_box_keeps_its_frame_with_a_non_ascii_story() {
        // PRUEBA CON DATOS QUE NO SEAN ASCII, y en el DIBUJADO y no solo en
        // `clip_value`: un recorte por caracteres dejaria las filas mas anchas que
        // el marco y el cuadro saldria roto en pantalla, que es un fallo que la
        // prueba de la funcion sola no ve.
        let mut s = confirm_worst_case();
        s.summary = "播放器在切换曲目时损坏需要尽快修复它以免影响用户".into();
        s.branch = "feat/播放器-修复".into();
        let screen = render_start_confirm(&s, 80, 24);
        // El marco sigue CERRADO en todas las filas del cuadro: si el recorte se
        // pasara, el `║` de la derecha se habria desplazado o comido.
        let framed: Vec<&str> = screen
            .lines()
            .filter(|l| l.trim().starts_with('\u{2551}'))
            .collect();
        assert!(!framed.is_empty(), "no se pinto el cuadro:\n{}", screen);
        for l in &framed {
            assert!(
                l.trim().ends_with('\u{2551}'),
                "el marco quedo abierto: {:?}",
                l
            );
        }
        // EL EFECTO, que es lo que un recorte por caracteres rompe: el summary CJK
        // no cabe, asi que se recorta — y el recorte SE MARCA. Contando caracteres
        // la fila se llenaria igual pero ratatui la cortaria por el borde SIN `…`,
        // o sea un descarte silencioso en el dibujado. Este assert falla en el
        // EFECTO aunque el resto de los textos esten correctos.
        let story_row = screen
            .lines()
            .find(|l| l.contains("story "))
            .unwrap_or_else(|| panic!("no se pinto la fila:\n{}", screen));
        assert!(
            story_row.contains('…'),
            "el summary no-ASCII se corto sin marca: {:?}",
            story_row
        );
        // Y el aviso del Pull Request sigue estando: el caso no-ASCII no puede
        // costar la fila que M1 vino a salvar.
        assert!(screen.contains("pull request"), "\n{}", screen);
    }

    #[test]
    fn a_story_with_no_pull_request_sees_exactly_the_box_it_saw_before() {
        // La fila solo aparece cuando hay algo que decir: una story que nunca se
        // publico tiene que ver el mismo cuadro que antes de que esto existiera, y
        // anunciar lo que no hay es ruido.
        let screen = render_start_confirm(&confirm_with("", false), 80, 24);
        assert!(!screen.contains("pull request"), "{}", screen);
        // UNA PRUEBA NEGATIVA NECESITA UNA SONDA DE CONTROL. Sin ella este test
        // seguiria verde si la fila no se pintara NUNCA —que es exactamente el
        // defecto M1 de esta ronda—: mediria que no esta lo que ya no podia estar.
        // El mismo cuadro, con el unico cambio de que hay Pull Request, TIENE que
        // pintarla.
        let mut s = confirm_with("", false);
        s.pr_effect = crate::app::PrEffect::Dropped;
        let with = render_start_confirm(&s, 80, 24);
        assert!(
            with.contains("pull request"),
            "sonda: la fila no se pinta ni cuando lo hay:\n{}",
            with
        );
    }

    #[test]
    fn the_confirmation_says_when_the_description_is_cut() {
        // Un aviso que miente es peor que ninguno: lo que la sesion va a leer no
        // es la descripcion entera, y eso se acepta sabiendolo.
        let long = "linea\n".repeat(900);
        let screen = render_start_confirm(&confirm_with(&long, true), 80, 24);
        assert!(screen.contains("truncated"), "{}", screen);
        assert!(screen.contains("900 lines"), "{}", screen);
    }

    #[test]
    fn the_line_count_shown_is_the_one_the_orchestrator_would_write() {
        // Preview y ejecucion salen de la MISMA funcion. Si la interfaz contara
        // por su cuenta, prometeria un numero y el fichero tendria otro.
        let text = "# Que pasa\n\nSe para al cambiar de pista.\n\n- Firefox\n- Chrome";
        let expected = crate::orchestrator::preview_description(text).expect("hay texto");
        let screen = render_start_confirm(&confirm_with(text, false), 80, 24);
        assert!(
            screen.contains(&crate::orchestrator::lines(expected)),
            "la pantalla no ensena {} lineas:\n{}",
            expected,
            screen
        );
    }

    #[test]
    fn the_confirmation_never_dumps_the_description_text() {
        // Decision cerrada: NO se vuelca un extracto. El cuadro ya lleva
        // worktree, rama, transicion e imagenes, y a 80x24 el texto se corta —
        // un texto que no se renderiza no existe.
        let text = "PRIMERALINEARECONOCIBLE\nsegunda\ntercera";
        let screen = render_start_confirm(&confirm_with(text, false), 80, 24);
        assert!(!screen.contains("PRIMERALINEARECONOCIBLE"), "{}", screen);
        assert!(screen.contains("3 lines"), "{}", screen);
    }

    #[test]
    fn the_labels_stay_in_one_column_when_the_longest_one_is_shown() {
        // "description" son 11 caracteres: con la columna de 10 que habia antes,
        // el valor se pegaria a la etiqueta y romperia la alineacion de todas.
        let screen = render_start_confirm(&confirm_with("una linea", false), 80, 24);
        let line = screen
            .lines()
            .find(|l| l.contains("description"))
            .unwrap_or_else(|| panic!("no se pinto la linea:\n{}", screen));
        assert!(
            line.contains("description  "),
            "la etiqueta se come la separacion: {:?}",
            line
        );
    }

    #[test]
    fn the_confirmation_still_shows_the_worktree_the_branch_and_the_card() {
        // T09d y lo anterior INTACTO: la linea nueva no puede haber empujado
        // fuera del cuadro lo que ya se ensenaba, que es lo irreversible.
        let mut s = confirm_with("una linea", false);
        s.attachments = vec![crate::jira::Attachment {
            filename: "shot.png".into(),
            mime_type: "image/png".into(),
            size: 100,
            content_url: "https://x/attachment/content/1".into(),
        }];
        let screen = render_start_confirm(&s, 80, 24);
        assert!(screen.contains("worktree"), "{}", screen);
        assert!(screen.contains("branch"), "{}", screen);
        assert!(screen.contains("card"), "{}", screen);
        assert!(screen.contains("images"), "{}", screen);
        assert!(screen.contains("1 image"), "{}", screen);
        assert!(screen.contains("description"), "{}", screen);
        assert!(screen.contains("[y] start"), "{}", screen);
    }

    // ---- El badge de bloqueo, PINTADO ------------------------------------
    //
    // Hasta la ronda 7 no habia NINGUNA prueba del badge, y por eso el defecto
    // sobrevivio: la tarjeta de una sesion bloqueada que aun no habia pintado
    // marca en el titulo decia "· session open".
    //
    // Estas pruebas dibujan el TABLERO ENTERO a 80x24 con `draw` y leen la
    // pantalla, en vez de llamar a `pane_mark` y mirar los `Span`. Es a
    // proposito: llamar al ayudante protegeria su cuerpo pero no el enganche, y
    // borrar la llamada desde la tarjeta dejaria la prueba en verde.

    /// El tablero entero, dibujado a `w`x`h` y leido como texto.
    fn render_board(app: &App, w: u16, h: u16) -> String {
        crate::ui::drawn_screen(app, w, h)
    }

    /// El tablero dibujado SIN LA BARRA DE ESTADO: solo las tarjetas. El porque,
    /// en `ui::drawn_cards`.
    fn render_cards(app: &App, w: u16, h: u16) -> String {
        crate::ui::drawn_cards(app, w, h)
    }

    /// Un tablero de Jira con RM-9 en `In Progress`, atendida por `pane_id`
    /// segun el REGISTRO. `marked` dice si ese pane ademas aparece con marca en
    /// el titulo (`Marked`) o solo como vivo (`Silent`).
    fn board_with_assigned_pane(pane_id: &str, marked: bool) -> App {
        use crate::app::Jira;
        use crate::jira::Story;
        use crate::jira_board::{JiraBoard, ProjectLane};
        let board = JiraBoard {
            lanes: vec![ProjectLane::new(
                "RM".into(),
                "revolucionmusic".into(),
                vec![Story {
                    key: "RM-9".into(),
                    summary: "Arreglar el reproductor".into(),
                    status: "In Progress".into(),
                    status_category: "indeterminate".into(),
                    attachments: Vec::new(),
                    description: String::new(),
                    description_truncated: false,
                    comments: Vec::new(),
                }],
            )],
        };
        let mut a = App::empty(scratch_state(), Source::Jira(Jira {
            board,
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: std::collections::HashMap::new(),
            prod_urls: std::collections::HashMap::new(),
            mappings: Vec::new(),
            assignments: crate::store::Assignments::default(),
            gh: crate::github::Gh::unusable(),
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
        // Vivo SIEMPRE: es lo que distingue `Silent` de un pane muerto.
        a.live_panes = vec![pane_id.into()];
        a.panes = if marked {
            vec![crate::tmux::Pane {
                id: pane_id.into(),
                loc: "0:2.1".into(),
                window: "RM-9".into(),
                title: "RM-9 ✳".into(),
                state: State::Waiting,
                activity: 0,
            }]
        } else {
            Vec::new()
        };
        a
    }

    #[test]
    fn a_blocked_session_with_no_mark_in_its_title_still_flags_the_card() {
        // EL DEFECTO DE LA RONDA 7, REPRODUCIDO: pane vivo y registrado pero sin
        // marca en el titulo —una sesion parada en el dialogo de confianza de
        // Claude, que MEDIDO conserva el titulo del shell— y anotado como
        // bloqueado. La tarjeta decia "· session open" y el usuario no se
        // enteraba de que esa story le esperaba.
        let mut a = board_with_assigned_pane("%260", false);
        a.store.set_blocked("%260");
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("needs you"),
            "una story bloqueada tiene que pedir atencion aunque su pane no pinte marca:\n{}",
            screen
        );
        // Y no puede decir las dos cosas: "session open" para una tarjeta que
        // esta esperando al usuario es el aviso viejo, y dejarlo seria contar
        // dos verdades incompatibles en la misma tarjeta.
        assert!(
            !screen.contains(SILENT_MARK),
            "la tarjeta bloqueada no puede seguir anunciandose como sesion abierta:\n{}",
            screen
        );
    }

    #[test]
    fn a_blocked_session_that_does_paint_its_mark_flags_the_card_too() {
        // SONDA DE CONTROL: el caso que YA funcionaba tiene que seguir igual.
        // Sin esto, un `blocked_here` que devolviera siempre `true` pasaria la
        // prueba de arriba, y uno que devolviera siempre `false` no se
        // distinguiria de haber roto este.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_blocked("%260");
        let screen = render_board(&a, 80, 24);
        assert!(screen.contains("needs you"), "{}", screen);
    }

    #[test]
    fn a_session_that_is_not_blocked_never_asks_for_attention() {
        // La otra mitad de la sonda: sin el flag no hay badge, con marca y sin
        // ella. Es lo que impide que "pintarlo siempre" pase por arreglo.
        let marked = render_board(&board_with_assigned_pane("%260", true), 80, 24);
        assert!(!marked.contains("needs you"), "{}", marked);
        let silent = render_board(&board_with_assigned_pane("%260", false), 80, 24);
        assert!(!silent.contains("needs you"), "{}", silent);
        // Y sin bloqueo, el pane silencioso sigue diciendo lo que decia.
        assert!(silent.contains(SILENT_MARK), "{}", silent);
    }

    #[test]
    fn a_published_story_is_told_apart_from_one_still_in_progress() {
        // EL DEFECTO: `pane_mark` tenia marca para `⟳`, `⚑ needs you`,
        // `⏳ working`, `✳ waiting for you`, `· session open` y `· no pane`, y
        // NINGUNA para publicada. Una story con su Pull Request abierto se veia
        // exactamente igual que una en curso.
        //
        // Es la leccion de T11 sin aplicar: la barra de estado se sobrescribe en
        // el siguiente refresco, asi que el badge es el unico rastro que dura.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("PR open"),
            "una story publicada tiene que distinguirse en el tablero:\n{}",
            screen
        );

        // Y el caso que MAS importa: el pane ya no existe, que es lo normal
        // cuando la sesion termino y el usuario lo cerro. Si el badge se rindiera
        // aqui, desapareceria justo en el desenlace mas frecuente.
        let mut dead = board_with_assigned_pane("%260", false);
        dead.panes.clear();
        dead.store.set_published("RM-9", "/x", "feat/rm-9", None);
        let screen = render_board(&dead, 80, 24);
        assert!(
            screen.contains("PR open"),
            "el badge no puede depender de que el pane siga vivo:\n{}",
            screen
        );
    }

    #[test]
    fn a_story_with_no_pull_request_never_shows_the_published_badge() {
        // LA SONDA DE CONTROL: sin ella, un `published_here` que dijera que si a
        // todo pasaria el test de arriba y marcaria como publicada cualquier
        // story. Decir "hay PR" sin haberlo es la peor version de un aviso que
        // miente.
        let marked = render_board(&board_with_assigned_pane("%260", true), 80, 24);
        assert!(!marked.contains("PR open"), "{}", marked);
        let silent = render_board(&board_with_assigned_pane("%260", false), 80, 24);
        assert!(!silent.contains("PR open"), "{}", silent);

        // Y el flag es de ESA STORY, no de cualquiera: anotando otra clave, esta
        // tarjeta sigue sin badge. Es la sonda que comprueba que se resuelve por
        // `story_key` de verdad y no que el badge se pinte a todo el mundo.
        let mut other = board_with_assigned_pane("%260", true);
        other.store.set_published("VT-3", "/x", "feat/vt-3", None);
        let screen = render_board(&other, 80, 24);
        assert!(
            !screen.contains("PR open"),
            "el badge tiene que resolverse por id, no pintarse a cualquiera:\n{}",
            screen
        );
    }

    // ---- LAS DOS MARCAS DEL REVIEW (T13), PINTADAS -----------------------

    #[test]
    fn a_story_with_changes_requested_says_so_on_the_card() {
        // La barra de estado se sobrescribe en el siguiente refresco, asi que el
        // badge es el UNICO rastro que dura: es la misma leccion que costo el
        // badge de publicada.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_changes_requested("RM-9");
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("review changes"),
            "una story con cambios pedidos tiene que decirlo:\n{}",
            screen
        );
        // Y GANA a `⇧ PR open`, que es la noticia vieja del mismo Pull Request.
        assert!(
            !screen.contains("PR open"),
            "la noticia nueva tapa a la vieja:\n{}",
            screen
        );
        // MISMA FAMILIA VISUAL que `⚑ needs you`: para el usuario las dos dicen
        // "algo espera por ti", y darles distintivos distintos las haria leer como
        // cosas distintas.
        assert!(
            CHANGES_MARK.starts_with('⚑'),
            "tiene que compartir el simbolo del aviso: {}",
            CHANGES_MARK
        );
    }

    #[test]
    fn the_review_badges_survive_the_pane_dying() {
        // EL CASO MAS FRECUENTE: tras publicar, la sesion termina y el usuario
        // cierra el pane. Si el badge se rindiera aqui, desapareceria justo en el
        // desenlace normal — y entonces no seria un rastro durable de nada.
        //
        // Es la razon de que las dos marcas vayan por `story_key` y no por
        // `pane_id`: aqui la ASIGNACION tampoco existe ya (la poda se la llevo),
        // asi que un badge resuelto contra el registro moriria igual.
        let cases: [(fn(&mut crate::store::Store), &str); 2] = [
            (
                |s: &mut crate::store::Store| s.set_changes_requested("RM-9"),
                "review changes",
            ),
            (
                |s: &mut crate::store::Store| s.set_approved("RM-9"),
                "approved",
            ),
        ];
        for (set, want) in cases {
            let mut a = board_with_assigned_pane("%260", false);
            a.panes.clear();
            a.live_panes = Vec::new();
            if let Source::Jira(j) = &mut a.source {
                j.assignments = crate::store::Assignments::default();
            }
            set(&mut a.store);
            let screen = render_board(&a, 80, 24);
            assert!(
                screen.contains(want),
                "el badge no puede morir con el pane ni con la asignacion:\n{}",
                screen
            );
        }
    }

    #[test]
    fn an_approved_story_says_so_without_claiming_it_can_be_merged() {
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_approved("RM-9");
        // SIN LA BARRA: lo que se mide es lo que LA TARJETA afirma, y la barra
        // pinta la lista de teclas —donde `[m] merge PR` dice lo que el usuario
        // PUEDE hacer, que es otra cosa—. Con la pantalla entera, esta asercion
        // pasaba a medir tambien esa lista y anadir la tecla la tumbaba: un rojo
        // que miente sobre su causa.
        let screen = render_cards(&a, 80, 24);
        assert!(screen.contains("approved"), "{}", screen);
        // NO dice "ready to merge": lo que consta es que un revisor aprobo, no que
        // el merge pueda hacerse (puede faltar CI, u otro revisor). Lo que averigua
        // si el merge cabe es pulsar `m`, y afirmarlo aqui seria un aviso que
        // miente.
        assert!(!screen.contains("merge"), "{}", screen);
        // Y NO lleva el `⚑`: una aprobacion no espera nada de ti, asi que no puede
        // llevar el simbolo que significa exactamente eso.
        assert!(
            !APPROVED_MARK.contains('⚑'),
            "aprobar no pide nada al usuario: {}",
            APPROVED_MARK
        );
    }

    #[test]
    fn a_story_with_no_review_never_shows_either_review_badge() {
        // LA SONDA DE CONTROL de los tres de arriba: sin ella, unas marcas que se
        // pintaran siempre los pasarian todos, y cualquier story se anunciaria
        // como aprobada o con cambios pedidos. Decir eso sin que sea cierto es la
        // peor version de un aviso que miente.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        let screen = render_board(&a, 80, 24);
        assert!(!screen.contains("review changes"), "{}", screen);
        assert!(!screen.contains("approved"), "{}", screen);
        assert!(screen.contains("PR open"), "sonda: la de publicada si:\n{}", screen);

        // Y son de ESA story, no de cualquiera: marcando otra clave, esta tarjeta
        // sigue limpia. Es lo que comprueba que se resuelven POR ID y no por la
        // marca del titulo del pane.
        let mut other = board_with_assigned_pane("%260", true);
        other.store.set_changes_requested("RM-99");
        other.store.set_approved("VT-3");
        let screen = render_board(&other, 80, 24);
        assert!(!screen.contains("review changes"), "{}", screen);
        assert!(!screen.contains("approved"), "{}", screen);
    }

    #[test]
    fn a_blocked_session_still_wins_over_the_review_badge() {
        // El orden importa: un bloqueo es lo que te pide algo AHORA —la sesion
        // esta parada esperandote— y gana a "el revisor pidio cambios", que es
        // trabajo que puedes coger cuando quieras. Sin esto, una sesion parada se
        // anunciaria como una story revisada y el usuario no iria a mirarla.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_blocked("%260");
        a.store.set_changes_requested("RM-9");
        let screen = render_board(&a, 80, 24);
        assert!(screen.contains("needs you"), "{}", screen);
        assert!(!screen.contains("review changes"), "{}", screen);
    }

    #[test]
    fn a_story_whose_polling_stopped_says_so_on_the_card() {
        // EL RASTRO DURABLE del defecto B1, LEIDO DE LA PANTALLA a 80x24. La barra
        // se sobrescribe en el siguiente refresco, asi que si esto no llega a la
        // tarjeta el usuario ve el aviso una vez y lo pierde — mientras ckan sigue
        // sin pollear y sin volver a decirlo.
        //
        // Y gana a `⇧ PR open`, que es la mentira que habia: la tarjeta afirmaba
        // que hay un Pull Request VIGILADO cuando el polling llevaba muerto desde
        // que se borro el worktree.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.polling_stopped.push("RM-9".into());
        let screen = render_board(&a, 80, 24);
        assert!(screen.contains("polling stopped"), "{}", screen);
        assert!(
            !screen.contains("PR open"),
            "no puede seguir afirmando que hay un PR vigilado:\n{}",
            screen
        );
    }

    #[test]
    fn the_unconfirmed_merge_mark_asks_for_work_and_beats_what_it_would_hide() {
        // LA FAMILIA Y LA PRECEDENCIA de la marca nueva, en la pantalla.
        //
        // FAMILIA `⚑` porque PIDE TRABAJO: ir a mirar GitHub. Es el mismo criterio
        // que separa `⚑ review changes` de `⇧ approved`, y el que hace que
        // `⇧ merged` NO lo lleve: aquella informa de un desenlace y esta pide una
        // comprobacion.
        assert!(
            MERGE_UNCONFIRMED_MARK.starts_with('⚑'),
            "esta marca pide trabajo al usuario, asi que lleva el mismo simbolo que \
             las otras dos que lo piden: {}",
            MERGE_UNCONFIRMED_MARK
        );
        // SONDA DE CONTROL de esa afirmacion: la marca del merge que SI consta no lo
        // lleva. Sin ella, un `⚑` en todas las marcas pasaria la asercion de arriba
        // sin que el simbolo distinguiera nada.
        assert!(
            !MERGED_MARK.contains('⚑'),
            "si todas lo llevaran, el simbolo no separaria nada: {}",
            MERGED_MARK
        );
        // Y no afirma NINGUNO de los dos desenlaces: "merged" seria afirmar lo que
        // no consta, y "not merged" tambien.
        assert!(
            !MERGE_UNCONFIRMED_MARK.contains("not merged"),
            "lo que consta es que NO CONSTA: {}",
            MERGE_UNCONFIRMED_MARK
        );

        // LA PRECEDENCIA, EN LA PANTALLA: gana a `⇧ approved`, que es la marca que
        // la story lleva puesta justo cuando esto ocurre y la que se quedaba
        // afirmando que todo iba bien mientras el merge se perdia en la barra.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_approved("RM-9");
        // SONDA DE CONTROL: sin la duda, `⇧ approved` SI se ve. Sin esto, una
        // tarjeta que no pintara nada pasaria la asercion negativa de abajo.
        let before = render_cards(&a, 80, 24);
        assert!(
            before.contains(APPROVED_MARK),
            "sonda: `approved` se ve mientras no hay duda:\n{}",
            before
        );

        a.store.set_merge_unconfirmed("RM-9");
        let after = render_cards(&a, 80, 24);
        assert!(
            after.contains(MERGE_UNCONFIRMED_MARK),
            "la duda del merge tiene que verse en la tarjeta:\n{}",
            after
        );
        assert!(
            !after.contains(APPROVED_MARK),
            "`approved` no menciona que hay un merge en el aire: dejarla ganar es el \
             defecto entero:\n{}",
            after
        );
    }

    #[test]
    fn the_polling_stopped_mark_beats_the_review_verdicts_it_contradicts() {
        // LA PRECEDENCIA, con las dos poblaciones que puede tapar. Las tres marcas
        // hablan del mismo Pull Request y esta dice que ckan YA NO ESTA MIRANDO, o
        // sea que ninguna de las otras se va a actualizar nunca mas: dejarlas
        // ganar pintaria un veredicto que puede estar rancio para siempre.
        //
        // Se prueban LAS DOS —`⚑ review changes` y `⇧ approved`— porque arreglar
        // una y olvidarse de la otra es la instancia y no la clase, que es el
        // defecto que ya costo cinco rondas en este proyecto.
        let cases: [(fn(&mut crate::store::Store), &str); 2] = [
            (
                |s: &mut crate::store::Store| s.set_changes_requested("RM-9"),
                "review changes",
            ),
            (
                |s: &mut crate::store::Store| s.set_approved("RM-9"),
                "approved",
            ),
        ];
        for (set, hidden) in cases {
            let mut a = board_with_assigned_pane("%260", true);
            a.store.set_published("RM-9", "/x", "feat/rm-9", None);
            set(&mut a.store);
            // SONDA DE CONTROL: sin la marca de polling parado, el veredicto SI se
            // ve. Sin esto, una tarjeta que no pintara nada pasaria el assert de
            // abajo igual de bien.
            let before = render_board(&a, 80, 24);
            assert!(
                before.contains(hidden),
                "sonda: {} tiene que verse cuando el polling sigue vivo:\n{}",
                hidden,
                before
            );

            a.store.polling_stopped.push("RM-9".into());
            let screen = render_board(&a, 80, 24);
            assert!(screen.contains("polling stopped"), "{}", screen);
            assert!(
                !screen.contains(hidden),
                "{} no puede ganar a un polling parado: es un veredicto que ya no \
                 se actualiza:\n{}",
                hidden,
                screen
            );
        }
    }

    #[test]
    fn a_blocked_session_still_wins_over_the_polling_stopped_mark() {
        // Y ESTA pierde contra el bloqueo de la sesion, por el MISMO criterio que
        // las demas marcas de review: un bloqueo es lo que esta parado AHORA
        // esperando al usuario. La precedencia es una cadena y hay que medir el
        // eslabon nuevo por los dos lados, no solo por el que se acaba de anadir.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.polling_stopped.push("RM-9".into());
        a.store.set_blocked("%260");
        let screen = render_board(&a, 80, 24);
        assert!(screen.contains("needs you"), "{}", screen);
        assert!(!screen.contains("polling stopped"), "{}", screen);
    }

    #[test]
    fn every_review_mark_fits_the_narrowest_section() {
        // Su longitud es el mismo supuesto fragil que la de las otras marcas:
        // tienen que caber en la seccion mas estrecha que llega a dibujarse. El
        // ancho REAL sale del `Layout`, no de un numero cableado, para que la
        // medida no se quede obsoleta si el reparto cambia.
        //
        // Con el `⟳ ` de continuous delante, que es el peor caso: las dos cosas
        // pueden verse a la vez.
        //
        // LAS TRES marcas y no dos: la del polling parado entra en la misma lista
        // porque su longitud es el mismo supuesto fragil, y dejarla fuera seria
        // volver a medir la instancia en vez de la clase.
        let text = NARROWEST_SECTION - 2; // la barra lateral y su espacio
        for mark in [
            CHANGES_MARK,
            APPROVED_MARK,
            POLLING_STOPPED_MARK,
            // La del merge entra el dia que nace, y por la misma razon que la del
            // polling parado: su longitud es el mismo supuesto fragil, y dejarla
            // fuera seria medir la instancia en vez de la clase.
            MERGED_MARK,
            // Y la de la duda del merge, que es LA MAS ANCHA de las seis (19
            // columnas, 21 con el `⟳ `) o sea el peor caso vigente: quien anada una
            // palabra ahi es quien primero se sale.
            MERGE_UNCONFIRMED_MARK,
            // Y la del despliegue preparado, que entra el dia que nace por la misma
            // razon que las dos de arriba: su longitud es el mismo supuesto fragil.
            // MEDIDO: 17 columnas, 19 con el `⟳ `, asi que no mueve el peor caso —
            // que sigue siendo `⚑ merge unconfirmed` con 21.
            DEPLOY_READY_MARK,
            // Y la de la comprobacion de produccion, que entra el dia que nace por
            // la misma razon que las demas. MEDIDO: 15 columnas, 17 con el `⟳ `,
            // asi que tampoco mueve el peor caso.
            PROD_CHECK_MARK,
        ] {
            let worst = format!("⟳ {}", mark);
            assert!(
                worst.chars().count() <= text,
                "{} mide {} columnas para {}: {}",
                mark,
                worst.chars().count(),
                text,
                worst
            );
        }
    }

    #[test]
    fn a_flagged_card_whose_pane_died_asks_to_start_it_again() {
        // El pane muerto NO lleva badge: no puede necesitar nada de nadie, y lo
        // que la tarjeta tiene que decir es como re-arrancarlo. Es la unica
        // diferencia deliberada con `continuous_here`; ver `blocked_here`.
        let mut a = board_with_assigned_pane("%260", false);
        a.store.set_blocked("%260");
        a.live_panes = Vec::new(); // el pane murio de verdad
        let screen = render_board(&a, 80, 24);
        assert!(!screen.contains("needs you"), "{}", screen);
        assert!(screen.contains(ORPHAN_KEY), "{}", screen);
    }

    // ---- La seleccion no se sale de la pantalla dentro de un swimlane ------

    /// Un tablero de Jira con `n` stories en TODO en una sola lane.
    fn board_with_n_todo(n: usize) -> App {
        use crate::app::Jira;
        use crate::jira::Story;
        use crate::jira_board::{JiraBoard, ProjectLane};
        let stories: Vec<Story> = (1..=n)
            .map(|i| Story {
                key: format!("VT-{}", 40 + i),
                summary: format!("Historia numero {} del proyecto", i),
                status: "To Do".into(),
                status_category: "new".into(),
                attachments: Vec::new(),
                description: String::new(),
                description_truncated: false,
                comments: Vec::new(),
            })
            .collect();
        App::empty(scratch_state(), Source::Jira(Jira {
            board: JiraBoard {
                lanes: vec![ProjectLane::new("VT".into(), "vortextual".into(), stories)],
            },
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: std::collections::HashMap::new(),
            prod_urls: std::collections::HashMap::new(),
            mappings: Vec::new(),
            assignments: crate::store::Assignments::default(),
            gh: crate::github::Gh::unusable(),
        }))
    }

    #[test]
    fn the_selection_stays_on_screen_while_you_walk_down_a_full_swimlane() {
        // EL FALLO DE LA RONDA 7, REPRODUCIDO PASO A PASO: 7 tarjetas en TODO a
        // 80x24. Tras `Down`x5 no habia NINGUNA tarjeta marcada en pantalla,
        // pero pulsar `c` contestaba sobre una de ellas — el cursor estaba en
        // una tarjeta invisible. Con `s` eso es arrancar la story equivocada.
        //
        // El swimlane si scrolleaba (`▲ more`), pero DENTRO de la lane las
        // tarjetas no.
        let mut a = board_with_n_todo(7);
        for step in 0..7 {
            let key = a
                .selected()
                .and_then(|(l, i)| {
                    if let Source::Jira(j) = &a.source {
                        j.board.stories(l, a.col).get(i).map(|s| s.key.clone())
                    } else {
                        None
                    }
                })
                .expect("siempre hay una tarjeta seleccionada");
            let screen = render_board(&a, 80, 24);
            assert!(
                screen.contains(&key),
                "paso {}: la tarjeta seleccionada ({}) no esta en pantalla:\n{}",
                step,
                key,
                screen
            );
            a.move_row(1);
        }
    }

    #[test]
    fn the_selected_card_is_visible_in_the_tmux_board_too() {
        // El MISMO fallo en el otro tablero: un dato medido en un sitio no es un
        // dato universal, y las dos vistas comparten `draw_section` pero no las
        // tarjetas — una de pane gasta 6 lineas y una de story 5.
        let mut a = App::empty(scratch_state(), Source::Tmux);
        for i in 1..=8 {
            a.store.prompts.push(crate::store::Prompt {
                text: format!("Prompt numero {} para la sesion", i),
                lane: 0,
            });
        }
        a.col = Col::Todo;
        for step in 0..8 {
            let text = a
                .selected()
                .and_then(|(_, i)| a.store.prompts.get(i).map(|p| p.text.clone()))
                .expect("siempre hay un prompt seleccionado");
            let screen = render_board(&a, 80, 24);
            // La primera palabra distintiva basta: el texto se parte al pintar.
            let needle = text.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
            assert!(
                screen.contains(&needle),
                "paso {}: el prompt seleccionado ({}) no esta en pantalla:\n{}",
                step,
                needle,
                screen
            );
            a.move_row(1);
        }
    }

    #[test]
    fn a_column_that_hides_cards_says_so_at_both_ends() {
        // MEDIDO por el auditor: 15 tarjetas en una lane, 9 visibles, 4
        // escondidas arriba y NINGUN indicador. El scroll de dentro de la
        // columna es de la ronda 7; antes la columna no scrolleaba, asi que
        // nada podia esconderse en silencio.
        //
        // Se mide con las TRES columnas pobladas, no con una sola: `contains`
        // sobre un tablero de una columna sigue siendo cierto aunque la marca
        // haya borrado texto de la columna vecina, que es donde vivia el
        // defecto de la ronda 8.
        let mut a = board_with_full_columns(15, 6, 4);
        a.col = Col::Todo;
        for _ in 0..12 {
            a.move_row(1);
        }
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("▲ more"),
            "con tarjetas escondidas arriba tiene que avisarlo:\n{}",
            screen
        );
        assert!(
            screen.contains("▼ more"),
            "con tarjetas escondidas abajo tiene que avisarlo:\n{}",
            screen
        );
        // Y la marca NO se come la seleccion: eso seria reintroducir M3.
        assert!(
            screen.contains("VT-13"),
            "la seleccion tiene que verse entera:\n{}",
            screen
        );
        assert_no_marker_eats_text(&screen, "avisa en los dos extremos");
    }

    #[test]
    fn the_marker_walks_off_at_the_ends_of_the_column() {
        // SONDA DE CONTROL de la de arriba: pintar las dos marcas SIEMPRE
        // tambien la pasaria, y estaria mintiendo en los extremos —diciendo que
        // hay algo escondido arriba cuando se esta viendo la primera tarjeta—,
        // que es justo lo que la guia llama un aviso que miente.
        let top = render_board(&board_with_n_todo(15), 80, 24);
        assert!(
            !top.contains("▲ more"),
            "en la primera tarjeta no hay nada escondido arriba:\n{}",
            top
        );
        assert!(top.contains("▼ more"), "{}", top);

        let mut a = board_with_n_todo(15);
        for _ in 0..14 {
            a.move_row(1);
        }
        let bottom = render_board(&a, 80, 24);
        assert!(
            !bottom.contains("▼ more"),
            "en la ultima tarjeta no hay nada escondido abajo:\n{}",
            bottom
        );

        // Y con lo que cabe de sobra no sobra ninguna marca.
        let few = render_board(&board_with_n_todo(2), 80, 24);
        assert!(
            !few.contains("▲ more") && !few.contains("▼ more"),
            "sin nada escondido no se avisa de nada:\n{}",
            few
        );
    }

    #[test]
    fn the_selection_survives_the_markers_while_you_walk_the_whole_column() {
        // La marca ocupa una linea, asi que el riesgo de este arreglo es tapar
        // la tarjeta seleccionada: la prioridad es que la seleccion se vea
        // ENTERA. Se recorre la columna entera comprobando las dos cosas a la
        // vez, en los DOS tableros, porque `render_cards` es comun.
        for n in [12usize, 15, 20] {
            let mut a = board_with_n_todo(n);
            for step in 0..n {
                let key = a
                    .selected()
                    .and_then(|(l, i)| {
                        if let Source::Jira(j) = &a.source {
                            j.board.stories(l, a.col).get(i).map(|s| s.key.clone())
                        } else {
                            None
                        }
                    })
                    .expect("siempre hay una tarjeta seleccionada");
                let screen = render_board(&a, 80, 24);
                assert!(
                    screen.contains(&key),
                    "n={} paso {}: la seleccion ({}) no esta entera en pantalla:\n{}",
                    n,
                    step,
                    key,
                    screen
                );
                a.move_row(1);
            }
        }
    }

    /// Un tablero con las TRES columnas pobladas y summaries que llegan al
    /// borde derecho. Hace falta para medir el solapamiento de la marca: con
    /// una sola columna la marca cae siempre sobre la columna que scrollea, y
    /// el caso que se rompia —una columna SIN seleccion, que no reservaba
    /// fila— no llega a existir.
    fn board_with_full_columns(todo: usize, doing: usize, waiting: usize) -> App {
        // Por defecto, summaries ASCII largos.
        board_with_full_columns_named(todo, doing, waiting, |i| {
            // Suficientemente largo para llegar al borde derecho de la caja:
            // ahi es donde se pinta la marca, y por tanto donde el
            // solapamiento se puede MEDIR.
            format!("historia {} que llega hasta el borde derecho del todo", i)
        })
    }

    /// Igual que `board_with_full_columns`, pero el summary lo decide quien
    /// llama. Se parametriza para poder repetir la misma medida con texto no
    /// ASCII sin duplicar el tablero.
    fn board_with_full_columns_named<S>(
        todo: usize,
        doing: usize,
        waiting: usize,
        summary: S,
    ) -> App
    where
        S: Fn(usize) -> String,
    {
        use crate::app::Jira;
        use crate::jira::Story;
        use crate::jira_board::{JiraBoard, ProjectLane};
        let mut stories: Vec<Story> = Vec::new();
        let push = |n: usize, status: &str, cat: &str, prefix: &str, out: &mut Vec<Story>| {
            for i in 1..=n {
                out.push(Story {
                    key: format!("{}-{}", prefix, i),
                    summary: summary(i),
                    status: status.into(),
                    status_category: cat.into(),
                    attachments: Vec::new(),
                    description: String::new(),
                    description_truncated: false,
                    comments: Vec::new(),
                });
            }
        };
        push(todo, "To Do", "new", "VT", &mut stories);
        push(doing, "In Progress", "indeterminate", "VP", &mut stories);
        push(waiting, "Blocked", "indeterminate", "VW", &mut stories);
        App::empty(scratch_state(), Source::Jira(Jira {
            board: JiraBoard {
                lanes: vec![ProjectLane::new("VT".into(), "vortextual".into(), stories)],
            },
            client: crate::jira::JiraClient::new(&crate::config::JiraConfig {
                url: "https://example.atlassian.net".into(),
                email: "x@example.com".into(),
                token: crate::config::Secret::new("t"),
            }),
            repos: std::collections::HashMap::new(),
            prod_urls: std::collections::HashMap::new(),
            mappings: Vec::new(),
            assignments: crate::store::Assignments::default(),
            gh: crate::github::Gh::unusable(),
        }))
    }

    /// Comprueba que ninguna marca de la pantalla ha borrado texto de una
    /// tarjeta. Delante de una marca solo puede haber relleno: si hay una
    /// letra pegada, esa letra es la ultima que sobrevivio al estampado y las
    /// siguientes se perdieron. Se miran TODAS las apariciones de cada fila,
    /// no la primera, porque en un tablero de tres columnas hay hasta tres
    /// marcas por linea y la que solapaba era una de las de la derecha.
    fn assert_no_marker_eats_text(screen: &str, ctx: &str) {
        for line in screen.lines() {
            for mark in ["▲ more", "▼ more"] {
                for (at, _) in line.match_indices(mark) {
                    let head = &line[..at];
                    assert!(
                        head.is_empty() || head.ends_with(' '),
                        "{}: la marca {} esta pegada a texto de tarjeta, lo ha truncado: {:?}\n{}",
                        ctx,
                        mark,
                        line,
                        screen
                    );
                }
            }
        }
    }

    #[test]
    fn the_marker_never_eats_a_character_of_any_card() {
        // EL DEFECTO DE LA RONDA 8, REPRODUCIDO: la marca se estampaba encima
        // de lo ya pintado, asi que en las columnas SIN seleccion —que no
        // reservaban fila— borraba texto de la tarjeta. Medido a 80x24 con las
        // tres columnas pobladas: la ultima fila de IN PROGRESS salia como
        // `borde derecho de▼ more`, y `l todo` desaparecia. Es un descarte
        // silencioso, la clase de defecto que A3 venia a corregir.
        //
        // Se mide comparando la pantalla CON marca contra la misma pantalla
        // sin ella: quitando las marcas, las dos tienen que ser iguales. Si la
        // marca hubiera borrado un caracter, la diferencia sobrevive al
        // borrado y el test cae. Un `contains("▼ more")` no lo veria.
        let mut a = board_with_full_columns(15, 6, 4);
        a.col = Col::Todo;
        for _ in 0..12 {
            a.move_row(1);
        }
        let with = render_board(&a, 80, 24);
        assert!(
            with.contains("▲ more") && with.contains("▼ more"),
            "la sonda no MIDE si no hay marcas que solapar:\n{}",
            with
        );
        assert_no_marker_eats_text(&with, "tres columnas pobladas");
        // Y el summary completo de una tarjeta de OTRA columna, la que no
        // tiene la seleccion, sigue entero: es justo el que se cortaba.
        assert!(
            with.contains("hasta el borde derecho"),
            "una tarjeta de la columna sin seleccion ha quedado cortada:\n{}",
            with
        );
        // Recorrer la columna entera, porque el solapamiento depende de donde
        // caiga el scroll y una sola posicion no lo cubre.
        for step in 0..15 {
            let s = render_board(&a, 80, 24);
            assert_no_marker_eats_text(&s, &format!("paso {}", step));
            a.move_row(1);
        }
    }

    #[test]
    fn the_tmux_column_announces_what_it_hides_too() {
        // Un dato medido en un sitio no es un dato universal: `render_cards` es
        // comun, pero las tarjetas no —una de prompt gasta 3 lineas y una de
        // story 5—, asi que el scroll cae en sitios distintos.
        let mut a = App::empty(scratch_state(), Source::Tmux);
        for i in 1..=15 {
            a.store.prompts.push(crate::store::Prompt {
                // El texto tiene que LLEGAR al borde derecho de la caja: ahi
                // es donde se pinta la marca, y con un prompt corto el test no
                // MIDE el solapamiento. Comprobado por mutacion: con
                // "Prompt numero N para la sesion" este test seguia verde
                // aunque la marca borrase texto.
                text: format!("Prompt numero {} que llega hasta el borde derecho del todo", i),
                lane: 0,
            });
        }
        a.col = Col::Todo;
        for _ in 0..12 {
            a.move_row(1);
        }
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("▲ more") && screen.contains("▼ more"),
            "el tablero de tmux tiene que avisar igual:\n{}",
            screen
        );
        assert!(
            screen.contains("Prompt numero 12"),
            "la seleccion tiene que verse entera:\n{}",
            screen
        );
        // El solapamiento se mide TAMBIEN aqui: `render_cards` es comun, pero
        // la caja del tablero de tmux tiene otro ancho y otras alturas de
        // tarjeta, asi que la marca cae en otro sitio.
        assert_no_marker_eats_text(&screen, "tablero de tmux");
        for step in 0..15 {
            let s = render_board(&a, 80, 24);
            assert_no_marker_eats_text(&s, &format!("tmux paso {}", step));
            a.move_row(1);
        }
    }

    #[test]
    fn the_marker_does_not_eat_a_wide_character_either() {
        // Un caracter CJK ocupa DOS columnas, asi que las fronteras del
        // recorte no coinciden con las de caracter y el desplazamiento cae en
        // sitios distintos que con ASCII. Se recorre la columna entera, con
        // las tres pobladas, comprobando que la seleccion se sigue viendo.
        //
        // ALCANCE MEDIDO, para que este test no prometa mas de lo que da: por
        // mutacion (quitar la reserva de fila) este caso NO cae, porque con
        // ideogramas el texto envuelve una celda antes de la columna donde se
        // pinta la marca y no queda ningun caracter que borrar. Quien MIDE el
        // solapamiento es `the_marker_never_eats_a_character_of_any_card`, en
        // ASCII. Aqui se cubre que el ancho doble no rompa ni el
        // desplazamiento ni la visibilidad de la seleccion.
        let mut a = board_with_full_columns_named(15, 6, 4, |i| {
            format!("historia {} 這是一個很長的中文標題會延伸到右邊", i)
        });
        a.col = Col::Todo;
        for step in 0..15 {
            let key = a
                .selected()
                .and_then(|(l, i)| {
                    if let Source::Jira(j) = &a.source {
                        j.board.stories(l, a.col).get(i).map(|s| s.key.clone())
                    } else {
                        None
                    }
                })
                .expect("siempre hay una tarjeta seleccionada");
            let screen = render_board(&a, 80, 24);
            assert_no_marker_eats_text(&screen, &format!("CJK paso {}", step));
            assert!(
                screen.contains(&key),
                "CJK paso {}: la seleccion ({}) no se ve entera:\n{}",
                step,
                key,
                screen
            );
            a.move_row(1);
        }
    }

    #[test]
    fn reserving_the_marker_rows_survives_a_box_with_almost_no_height() {
        // Reservar una fila por marca encoge el area de contenido, asi que una
        // caja muy baja o muy estrecha podria quedarse sin filas. Ahi no puede
        // haber panico ni desaparecer la seleccion: se degrada mostrando lo que
        // quepa. 80x24 es el minimo del usuario, pero el terminal se puede
        // encoger mientras ckan corre.
        for (w, h) in [(80u16, 24u16), (80, 14), (80, 10), (60, 24), (40, 24), (30, 12)] {
            let mut a = board_with_full_columns(15, 6, 4);
            a.col = Col::Todo;
            for _ in 0..12 {
                a.move_row(1);
            }
            let screen = render_board(&a, w, h);
            assert_no_marker_eats_text(&screen, &format!("{}x{}", w, h));
        }
    }

    #[test]
    fn a_section_nobody_selected_still_shows_its_first_cards() {
        // SONDA DE CONTROL: "scrollear siempre al final" tambien haria pasar la
        // prueba de arriba, y dejaria las columnas que el usuario no toca
        // mostrando sus ultimas tarjetas en vez de las primeras. Aqui la
        // seleccion esta en TODO, asi que TODO empieza por su primera tarjeta.
        let a = board_with_n_todo(7);
        let screen = render_board(&a, 80, 24);
        assert!(screen.contains("VT-41"), "{}", screen);
    }

    #[test]
    fn the_blocked_badge_fits_in_the_narrowest_section() {
        // Mismo presupuesto que la pista huerfana y la marca de `Silent`: sale
        // en el mismo sitio de la tarjeta. `Silent` no lleva `loc` por eso
        // mismo, y el badge tampoco lo lleva.
        let budget = NARROWEST_SECTION - 2;
        assert!(
            columns("⚑ needs you") <= budget,
            "el badge mide {} columnas y solo caben {}",
            columns("⚑ needs you"),
            budget
        );
    }

    #[test]
    fn the_published_badge_fits_in_the_narrowest_section() {
        // Mismo sitio de la tarjeta y mismo presupuesto que los demas. Se mide
        // CON el prefijo `⟳ ` delante, que es el peor caso real: una story puede
        // tener el modo continuous activo y estar publicada a la vez, y es el
        // unico badge que convive con ese prefijo (el de bloqueo tambien, y por
        // eso este test existe con la misma forma).
        //
        // La anchura la mide el RENDERIZADOR: `⇧` es de anchura ambigua y
        // contarlo como caracter podria dar un numero distinto del que ratatui
        // usa al dibujar.
        let budget = NARROWEST_SECTION - 2;
        let worst = format!("⟳ {}", PUBLISHED_MARK);
        assert!(
            columns(&worst) <= budget,
            "el badge con el prefijo mide {} columnas y solo caben {}: {}",
            columns(&worst),
            budget,
            worst
        );
    }

    // ---- el ancho REAL de la barra de estado, DIBUJADA a 80x24 ----

    /// Columnas del `status` que sobreviven al dibujado a 80x24. MEDIDO con este
    /// mismo backend, no deducido de la cadena de recortes: se pintaron alfabetos
    /// de 70 a 81 columnas y el ultimo que salio ENTERO fue el de 77; el de 78 ya
    /// perdio su ultima columna. Sale de 80 del terminal − 2 del marco − 1 del
    /// espacio que `draw_status` pone delante; el espacio de DETRAS no cuenta
    /// porque lo pisa el propio texto cuando desborda.
    ///
    /// No sustituye a `app::STATUS_COLS` (78) —ese es el presupuesto con el que
    /// se REDACTAN los mensajes, y ser uno mas estricto que la pantalla no rompe
    /// nada— pero es el numero con el que hay que MEDIR lo que se ve.
    const DRAWN_STATUS_COLS: usize = 77;

    /// La barra de estado del tablero ya dibujado, sin el marco ni el espacio
    /// que `draw_status` pone delante: lo que el usuario LEE, en columnas.
    fn drawn_status_bar(app: &App) -> String {
        let screen = render_board(app, 80, 24);
        let bar = screen
            .lines()
            .nth(22)
            .expect("la barra de estado es la penultima fila a 24 de alto")
            .to_string();
        // Fuera el `│` de cada lado y el espacio de apertura del `Span`.
        let inner: String = bar.chars().skip(2).collect();
        inner.trim_end_matches('│').to_string()
    }

    /// EL HUECO QUE ESTE TEST TAPA, y por que no bastaba el que ya habia.
    ///
    /// `orchestrator::every_publish_error_fits_the_status_bar_with_a_long_key`
    /// mide la CABECERA —`rsplit_once(" · ")`— sobre la CADENA, y contra 78. Con
    /// eso, un mensaje puede crecer cuanto quiera por detras y seguir en verde:
    /// **un test que mide la cabecera no mide el mensaje entero**. Y 78 no es lo
    /// que se ve: MEDIDO dibujando, la barra da 77 (ver `DRAWN_STATUS_COLS`).
    ///
    /// Aqui se mide el mensaje ENTERO en COLUMNAS —`Span::width`, que es lo que
    /// ratatui usa al pintar, no bytes ni `chars().count()`— y ademas se LEE LA
    /// PANTALLA de verdad. Que el mensaje entero no quepa esta BIEN: el ultimo
    /// campo es de longitud libre y puede cortarse. Lo que no puede cortarse es
    /// LO QUE CKAN HIZO, y eso es lo que se comprueba dentro de las 77.
    ///
    /// MEDIDO en el caso que lo motivo, `LostChild` con `PROJECT-1234`: el
    /// mensaje entero mide 209 columnas y solo se ven 77. Lo que se pierde son
    /// los argumentos de `gh` y el errno —el campo libre—; lo que se ve es
    /// `PROJECT-1234 · PR UNCONFIRMED · check GitHub before retrying · lost track
    /// of`, o sea el veredicto y la instruccion ENTEROS, que miden 60. Antes de
    /// esta ronda ahi cabia ademas un `Press p to try again` que ni se veia ni
    /// existia como tecla.
    #[test]
    fn what_ckan_did_is_visible_in_the_drawn_status_bar() {
        use crate::github::GhError;
        use crate::orchestrator::PublishError;
        use crate::worktree::WorktreeError;

        // La clave real del usuario es `VT-1xx`; `PROJECT-1234` es el caso ancho
        // razonable, el mismo con el que mide el test del orchestrator.
        const LONG_KEY: &str = "PROJECT-1234";

        // TODAS las variantes, no solo la que fallo: la clase, no la instancia.
        // Cada una con LO QUE CKAN HIZO —veredicto e instruccion— que tiene que
        // verse, y con el campo libre mas largo que da la realidad.
        let cases: Vec<(PublishError, &[&str])> = vec![
            (
                PublishError::Dirty {
                    worktree_path: "/home/me/revolucionmusic.com-project-1234".into(),
                },
                &["nothing published", "commit, press c, then signal done"],
            ),
            (
                PublishError::DirtyUnknown {
                    source: WorktreeError::Git {
                        what: "status --porcelain".into(),
                        status: Some(128),
                        stderr: "fatal: not a git repository (or any of the parent directories)"
                            .into(),
                    },
                },
                &["git FAILED", "nothing published", "press c, then signal done"],
            ),
            (
                PublishError::Push {
                    source: WorktreeError::Git {
                        what: "push origin feat/project-1234:feat/project-1234".into(),
                        status: Some(1),
                        stderr: "! [rejected] feat/project-1234 -> feat/project-1234 (fetch first)"
                            .into(),
                    },
                },
                &["push FAILED", "nothing published", "press c, then signal done"],
            ),
            (
                PublishError::Pr {
                    pushed: true,
                    source: GhError::PrFailed {
                        detail: "GraphQL: Resource not accessible by integration".into(),
                    },
                },
                &["PR NOT created", "branch pushed", "press c, then signal done"],
            ),
            (
                PublishError::Pr {
                    pushed: false,
                    source: GhError::PrFailed {
                        detail: "GraphQL: Resource not accessible by integration".into(),
                    },
                },
                &[
                    "PR NOT created",
                    "branch unchanged",
                    "press c, then signal done",
                ],
            ),
            // Los TRES desenlaces ambiguos, que son los que no llevan `RETRY` y
            // mandan a mirar GitHub.
            (
                PublishError::Pr {
                    pushed: true,
                    source: GhError::NoUrl {
                        what: "pr create --base main --head feat/project-1234".into(),
                        output: "Creating pull request for feat/project-1234 into main".into(),
                    },
                },
                &["PR UNCONFIRMED", "check GitHub before retrying"],
            ),
            (
                PublishError::Pr {
                    pushed: true,
                    source: GhError::TimedOut {
                        what: "pr create --base main --head feat/project-1234".into(),
                        secs: 60,
                    },
                },
                &["PR UNCONFIRMED", "check GitHub before retrying"],
            ),
            // EL CASO DE ESTA RONDA.
            (
                PublishError::Pr {
                    pushed: true,
                    source: GhError::LostChild {
                        what: "pr create --base main --head feat/project-1234".into(),
                        source: "No child processes (os error 10)".into(),
                    },
                },
                &["PR UNCONFIRMED", "check GitHub before retrying"],
            ),
        ];

        let mut app = board_with_assigned_pane("%260", false);
        for (e, must_show) in cases {
            // La clave delante, que es como lo compone `app::done_summary`.
            let msg = format!("{} · {}", LONG_KEY, e);
            app.status = msg.clone();
            let bar = drawn_status_bar(&app);

            // 1. LO QUE SE VE nunca pasa de las columnas medidas. Es la sonda de
            //    que estamos leyendo la barra y no la cadena de entrada.
            assert!(
                columns(bar.trim_end()) <= DRAWN_STATUS_COLS,
                "la barra dibujada mide {} columnas, mas de las {} que hay:\n[{}]",
                columns(bar.trim_end()),
                DRAWN_STATUS_COLS,
                bar
            );

            // 2. LO QUE CKAN HIZO SE VE, en la barra DIBUJADA. No en la cadena:
            //    un `contains` sobre `msg` pasaria con el veredicto en la
            //    columna 200.
            for needle in must_show {
                assert!(
                    bar.contains(needle),
                    "«{}» no se VE en la barra: el mensaje entero mide {} columnas \
                     y solo se dibujan {}.\nmensaje: {}\nbarra:   [{}]",
                    needle,
                    columns(&msg),
                    DRAWN_STATUS_COLS,
                    msg,
                    bar
                );
            }

            // 3. Y NINGUNA instruccion que contradiga al veredicto. Si el mensaje
            //    dice que hay que comprobar antes de reintentar, no puede ademas
            //    mandar reintentar: era el defecto de `LostChild`, que decia
            //    «Press p to try again» detras de «check GitHub before retrying».
            if bar.contains("check GitHub before retrying") {
                let lower = msg.to_lowercase();
                assert!(
                    !lower.contains("try again"),
                    "el veredicto manda comprobar y el texto manda reintentar: {}",
                    msg
                );
                assert!(
                    !lower.contains("press "),
                    "un desenlace ambiguo no nombra ninguna tecla de reintento: {}",
                    msg
                );
            }
        }
    }

    /// SONDA INVERTIDA de `DRAWN_STATUS_COLS`: demuestra que el test de arriba
    /// PUEDE fallar. Si la barra se leyera de la cadena en vez de la pantalla, o
    /// si el recorte no existiera, esto pasaria — y entonces el test de arriba no
    /// estaria midiendo nada.
    #[test]
    fn the_status_bar_really_cuts_at_the_measured_column() {
        let mut app = board_with_assigned_pane("%260", false);
        // Justo lo que cabe: se ve ENTERO.
        let fits: String = std::iter::repeat_n('x', DRAWN_STATUS_COLS).collect();
        app.status = fits.clone();
        assert!(
            drawn_status_bar(&app).contains(&fits),
            "{} columnas tienen que caber",
            DRAWN_STATUS_COLS
        );
        // Una columna mas: NO. Sin este segundo caso, `DRAWN_STATUS_COLS` podria
        // ser cualquier numero por debajo del real y nadie se enteraria.
        let over: String = std::iter::repeat_n('x', DRAWN_STATUS_COLS + 1).collect();
        app.status = over.clone();
        assert!(
            !drawn_status_bar(&app).contains(&over),
            "{} columnas NO pueden caber: la constante miente",
            DRAWN_STATUS_COLS + 1
        );
    }

    // ---- EL MERGE (T14) --------------------------------------------------

    #[test]
    fn a_merged_story_says_merged_and_replaces_every_other_pull_request_mark() {
        // La marca del merge es el FINAL del recorrido del Pull Request, asi que
        // gana a las cuatro que hablan de lo que aun puede pasarle. Se mide
        // PONIENDOLAS TODAS a la vez: con una sola, un orden equivocado pasaria.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_approved("RM-9");
        a.store.stop_polling("RM-9");
        a.store.set_merged("RM-9");
        let screen = render_cards(&a, 80, 24);
        assert!(screen.contains("merged"), "{}", screen);
        // Y NINGUNA de las otras: la tarjeta no puede afirmar dos cosas del mismo
        // Pull Request, y `⚑ polling stopped` pediria restaurar un worktree para
        // vigilar un PR que ya esta cerrado.
        for gone in ["PR open", "approved", "polling stopped", "review changes"] {
            assert!(
                !screen.contains(gone),
                "«{}» no puede seguir viendose sobre una story mergeada:\n{}",
                gone,
                screen
            );
        }
        // Y NO lleva el `⚑`: un PR mergeado no pide nada al usuario, asi que no
        // puede llevar el simbolo que significa exactamente eso.
        assert!(
            !MERGED_MARK.contains('⚑'),
            "un merge no pide trabajo a nadie: {}",
            MERGED_MARK
        );
        assert!(
            MERGED_MARK.contains('⇧'),
            "es la misma noticia del Pull Request, un paso mas: {}",
            MERGED_MARK
        );
    }

    #[test]
    fn a_story_that_is_not_merged_never_shows_the_merged_mark() {
        // LA SONDA DE CONTROL del test de arriba: sin ella, una marca que se
        // pintara siempre lo pasaria, y cualquier story se anunciaria como
        // mergeada. Decir eso sin que sea cierto es lo peor que esta tarjeta puede
        // hacer: el merge es la unica operacion que no se deshace.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_approved("RM-9");
        let screen = render_cards(&a, 80, 24);
        assert!(!screen.contains("merged"), "{}", screen);
        assert!(screen.contains("approved"), "sonda: la de aprobada si:\n{}", screen);

        // Y es de ESA story y no de cualquiera: marcando otra clave, esta tarjeta
        // sigue sin la marca. Es lo que comprueba que se resuelve POR CLAVE.
        a.store.set_merged("VT-3");
        let screen = render_cards(&a, 80, 24);
        assert!(
            !screen.contains("merged"),
            "la marca es de la story que se mergeo, no de la vecina:\n{}",
            screen
        );
    }

    #[test]
    fn a_blocked_session_still_beats_the_merged_mark() {
        // La UNICA que gana al merge: lo que esta parado AHORA. Es la misma regla
        // que rige a las otras cuatro marcas del Pull Request, y sin este test el
        // orden nuevo podria haberla roto por el camino.
        let mut a = board_with_assigned_pane("%260", true);
        a.store.set_published("RM-9", "/x", "feat/rm-9", None);
        a.store.set_merged("RM-9");
        a.store.set_blocked("%260");
        let screen = render_cards(&a, 80, 24);
        assert!(screen.contains("needs you"), "{}", screen);
        assert!(
            !screen.contains("merged"),
            "una sesion parada AHORA gana a una noticia del Pull Request:\n{}",
            screen
        );
    }

    #[test]
    fn merging_something_nobody_reviewed_says_so_before_accepting() {
        // EL MERGE SIN REVISAR SE OFRECE, PERO SE DICE.
        //
        // Antes esto era una puerta cerrada, y en un repo de un solo desarrollador
        // no se podia abrir NUNCA: GitHub no deja aprobar tu propio Pull Request,
        // asi que la aprobacion que se exigia no llegaba por ningun camino. Una
        // condicion que el usuario no puede cumplir no protege de nada.
        //
        // Lo que la sustituye es un aviso, y por eso hay que medir que SE DIBUJA:
        // *un texto que no se renderiza no existe*, y si se cayera del cuadro el
        // merge sin revisar pasaria callando, que es peor que la puerta.
        //
        // Se mide a 80x24, el minimo declarado, Y CON LA SONDA DE CONTROL en el
        // mismo test: la misma story con `unreviewed: false` NO lo pinta. Sin esa
        // mitad, encontrar el aviso no distinguiria "avisa cuando toca" de "avisa
        // siempre" — y un cuadro que grita en todos los merges deja de decir nada.
        let sin_revisar = {
            let mut a = board_with_assigned_pane("%261", true);
            a.mode = crate::app::Mode::MergeConfirm(Merge {
                story_key: "PROJECT-1234".into(),
                summary: "Arreglar el reproductor de audio en Safari".into(),
                worktree_path: std::path::PathBuf::from("/home/me/rm-project-1234"),
                branch: "feat/project-1234".into(),
                target: crate::orchestrator::done_state_label(),
                unreviewed: true,
                repo: std::path::PathBuf::from("/tmp/r"),
            });
            render_board(&a, 80, 24)
        };
        let aprobada = {
            let mut a = board_with_assigned_pane("%262", true);
            a.mode = crate::app::Mode::MergeConfirm(Merge {
                story_key: "PROJECT-1234".into(),
                summary: "Arreglar el reproductor de audio en Safari".into(),
                worktree_path: std::path::PathBuf::from("/home/me/rm-project-1234"),
                branch: "feat/project-1234".into(),
                target: crate::orchestrator::done_state_label(),
                unreviewed: false,
                repo: std::path::PathBuf::from("/tmp/r"),
            });
            render_board(&a, 80, 24)
        };

        // La aguja sale de LA CONSTANTE y no de una copia escrita a mano: si el
        // texto cambiara, el test lo sigue en vez de medir una cadena que ya no se
        // pinta. Se busca un trozo que quepa entero en el ancho del cuadro.
        let aguja = "nobody has reviewed";
        assert!(
            sin_revisar.contains(aguja),
            "el cuadro tiene que decir que NADIE lo ha revisado antes de que el \
             usuario acepte un merge irreversible. Buscando «{}» en:\n{}",
            aguja,
            sin_revisar
        );
        assert!(
            MERGE_UNREVIEWED.contains(aguja),
            "la aguja tiene que salir de la constante que se dibuja, o el test \
             mide una cadena que el producto ya no usa: {}",
            MERGE_UNREVIEWED
        );
        // SONDA DE CONTROL: aprobada, el aviso NO sale.
        assert!(
            !aprobada.contains(aguja),
            "una story APROBADA no puede llevar el aviso: un cuadro que avisa \
             siempre deja de avisar de nada:\n{}",
            aprobada
        );
        // Y los datos de siempre siguen ahi: el aviso se suma, no desplaza a la
        // rama, que es EL dato que decide sobre que cae la operacion.
        assert!(
            sin_revisar.contains("feat/project-1234"),
            "el aviso no puede haber empujado la rama fuera del cuadro:\n{}",
            sin_revisar
        );
    }

    #[test]
    fn the_merge_confirmation_says_what_is_going_to_happen_and_fits_at_80x24() {
        // UNA ACCION CON CONSECUENCIAS AVISA ANTES DE ACEPTAR, Y EL AVISO CABE.
        // Aqui las consecuencias no se deshacen, asi que el cuadro tiene que
        // ensenar los tres datos que deciden si el usuario acepta —que rama se
        // mergea, desde donde, y a donde va la tarjeta— Y la frase que dice que
        // esto es irreversible.
        //
        // Se mide DIBUJANDO a 80x24, que es el minimo declarado: un texto que no se
        // renderiza NO EXISTE.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::MergeConfirm(Merge {
            story_key: "PROJECT-1234".into(),
            summary: "Arreglar el reproductor de audio en Safari".into(),
            worktree_path: std::path::PathBuf::from(
                "/home/me/revolucionmusic.com-project-1234",
            ),
            branch: "feat/project-1234".into(),
            target: crate::orchestrator::done_state_label(),
            unreviewed: false,
            repo: std::path::PathBuf::from("/tmp/r"),
        });
        let screen = render_board(&a, 80, 24);

        // 1. LA TECLA QUE EL CUADRO ANUNCIA ES LA QUE `main.rs` ACEPTA.
        //
        //    # Los DOS agujeros que esto cierra, y por que no basta un `contains`
        //
        //    (a) Se lee LA FILA DEL CUADRO y no la pantalla entera: la barra de
        //        estado pinta esta misma cadena, asi que un `screen.contains(...)`
        //        se satisfacia SOLO CON LA BARRA y mutar el pie del cuadro dejaba la
        //        suite en verde.
        //
        //    (b) Y la tecla anunciada se EXTRAE del dibujado y se compara con la que
        //        `main.rs` acepta, en vez de compararla contra la constante que el
        //        propio cuadro pinta. Comparar contra la constante no ata NADA:
        //        mutarla mueve el cuadro Y el needle a la vez, asi que `[z] merge`
        //        —una tecla que no existe— seguia en verde. MEDIDO: esa mutacion
        //        daba 577 verdes.
        //
        //    Lo que se ata es la relacion entre DOS FUENTES INDEPENDIENTES: lo que
        //    el usuario LEE y lo que el binario HACE.
        let box_row = screen
            .lines()
            .find(|l| l.contains("╚"))
            .expect("el pie del cuadro del merge tiene que estar dibujado");
        // La tecla que el cuadro ANUNCIA, sacada de lo dibujado: `[y] merge` -> 'y'.
        let announced = box_row
            .split_once('[')
            .and_then(|(_, r)| r.split_once(']'))
            .map(|(k, _)| k.to_string())
            .unwrap_or_else(|| panic!("el cuadro no anuncia ninguna tecla:\n[{}]", box_row));
        assert_eq!(
            announced.chars().count(),
            1,
            "el cuadro anuncia {:?}, que no es UNA tecla:\n[{}]",
            announced,
            box_row
        );
        // Y LA QUE `main.rs` ACEPTA, leida de la fuente: ahi vive la decision.
        let merge_arm = include_str!("main.rs")
            .split("Mode::MergeConfirm(m) => match k.code {")
            .nth(1)
            .and_then(|s| s.split("_ =>").next())
            .expect("el brazo `MergeConfirm` tiene que existir en main.rs");
        assert!(
            merge_arm.contains(&format!("KeyCode::Char('{}')", announced)),
            "el CUADRO anuncia `{}` y `main.rs` NO la acepta: una instruccion que no \
             funciona es peor que ninguna.\ncuadro: [{}]\nmain.rs:{}",
            announced,
            box_row,
            merge_arm
        );
        // SONDA DE CONTROL de la comprobacion de arriba: una tecla que el brazo NO
        // ata tiene que fallarla. Sin esto, un `merge_arm` vacio —o un `split` que
        // se quedara con el fichero entero— la pasaria con cualquier tecla.
        assert!(
            !merge_arm.contains("KeyCode::Char('z')"),
            "esta sonda existe para demostrar que la comprobacion de arriba puede \
             fallar:\n{}",
            merge_arm
        );
        // LA CONFIRMACION NO SE ACEPTA CON LA TECLA QUE LA ABRE. Es el invariante
        // entero de esta ronda escrito donde se puede comprobar: con `m` aqui,
        // `mm` de una tecleada disparaba la unica operacion irreversible del
        // proyecto sin pintar un solo frame.
        assert!(
            !merge_arm.contains("KeyCode::Char('m')"),
            "la confirmacion del merge no puede aceptarse con la MISMA tecla que la \
             abre: `mm` seguidas mergearian:\n{}",
            merge_arm
        );
        // 2. Los tres datos que deciden.
        assert!(
            screen.contains("feat/project-1234"),
            "sin la rama el usuario no sabe sobre que cae el merge:\n{}",
            screen
        );
        assert!(
            screen.contains("PROJECT-1234"),
            "y de que story se habla:\n{}",
            screen
        );
        // El destino se nombra como la LISTA de candidatos, no como un estado
        // concreto: prometer `Done` a un proyecto que solo tenga `Resolved` seria
        // ensenar algo que no va a pasar.
        assert!(
            screen.contains("Done"),
            "el destino de la tarjeta tiene que verse:\n{}",
            screen
        );
        // 3. Y LA FRASE QUE DICE QUE NO SE DESHACE. Es lo unico que este cuadro
        //    aporta sobre el de arranque, asi que si se cae no queda cuadro.
        assert!(
            screen.contains("cannot be undone"),
            "el aviso de que esto es irreversible tiene que VERSE:\n{}",
            screen
        );
        // 4. Y NO se anuncia nada del worktree que ckan no vaya a hacer: no lo
        //    borra. Prometer una limpieza que no ocurre es una instruccion que
        //    miente, y la limpieza es otra tarea (T14b).
        assert!(
            !screen.to_lowercase().contains("delete"),
            "ckan no borra el worktree, asi que el cuadro no puede decirlo:\n{}",
            screen
        );
        // 5. NADA DEL CUADRO SE SALE POR SU BORDE. Se miden SOLO las filas del
        //    cuadro —las que llevan su marco doble `║`— y no la pantalla entera:
        //    el tablero de detras tiene emoji en sus cabeceras, y `columns()` los
        //    cuenta como una columna mientras el terminal les da dos, asi que medir
        //    esas filas seria medir un desajuste que no tiene nada que ver con este
        //    cuadro. Un rojo que miente sobre su causa es peor que un rojo.
        //
        //    El borde derecho tiene que estar EN la fila: si el contenido se
        //    hubiera salido, ratatui lo habria pisado.
        let box_rows: Vec<&str> = screen.lines().filter(|l| l.contains('║')).collect();
        assert!(
            box_rows.len() >= 5,
            "el cuadro tiene que estar dibujado:\n{}",
            screen
        );
        for line in &box_rows {
            assert!(
                line.matches('║').count() >= 2,
                "una fila del cuadro perdio su borde derecho, o sea que el \
                 contenido se salio:\n[{}]",
                line
            );
        }
        // 6. Y NO SE PIERDE NADA POR ABAJO: el aviso del sobrante NO aparece,
        //    porque el cuadro cabe. Si apareciera, algo se estaria cayendo.
        assert!(
            !screen.contains("cut off"),
            "a 80x24 el cuadro del merge tiene que caber entero:\n{}",
            screen
        );
        // 7. Y LA BARRA NO CONTRADICE AL CUADRO. Los dos hablan del mismo momento,
        //    asi que no pueden ofrecer teclas distintas: la barra llevaba el
        //    `[esc] cancel` generico, o sea que ESCONDIA la tecla que acepta —la
        //    unica que importa aqui— y presentaba como unica salida una de las
        //    muchas que cancelan. MEDIDO en la pantalla de verdad.
        let bar = screen
            .lines()
            .nth(22)
            .expect("la barra es la penultima fila a 24 de alto");
        assert!(
            bar.contains(MERGE_CONFIRM_KEYS),
            "la barra tiene que ofrecer la MISMA tecla que el cuadro:\n[{}]",
            bar
        );
        assert!(
            !bar.contains("[esc] cancel"),
            "la barra generica esconde la tecla que acepta:\n[{}]",
            bar
        );
    }

    #[test]
    fn two_long_branches_of_the_same_story_never_draw_the_same_in_the_merge_box() {
        // LA RAMA ES EL DATO QUE EL CUADRO MARCA EN ROJO porque es lo que decide
        // sobre que cae la operacion irreversible, y con el recorte por el final
        // dejaba de decidir nada: `…-playback-button-v1` y su `-v2` se dibujaban
        // IDENTICAS, o sea que el usuario aceptaba sin poder distinguir cual iba a
        // mergear.
        //
        // Se mide DIBUJANDO las dos y comparando las filas: un test sobre
        // `clip_middle` a secas ataria la funcion auxiliar y no SU USO, que es donde
        // vivia el defecto.
        let row_for = |branch: &str| {
            let mut a = board_with_assigned_pane("%260", true);
            a.mode = crate::app::Mode::MergeConfirm(Merge {
                story_key: "PROJECT-1234".into(),
                summary: "Arreglar el reproductor".into(),
                worktree_path: std::path::PathBuf::from("/home/me/x"),
                branch: branch.into(),
                target: crate::orchestrator::done_state_label(),
                unreviewed: false,
                repo: std::path::PathBuf::from("/tmp/r"),
            });
            render_board(&a, 80, 24)
                .lines()
                .find(|l| l.contains("merges"))
                .map(|l| l.to_string())
                .expect("la fila de la rama tiene que dibujarse")
        };

        const V1: &str = "feat/project-1234-add-the-continuous-playback-button-v1";
        const V2: &str = "feat/project-1234-add-the-continuous-playback-button-v2";
        // SONDA DE CONTROL: las dos ramas son LARGAS de verdad, o sea que el recorte
        // ENTRA. Sin esto, dos ramas que cupieran enteras pasarian el test sin medir
        // el recorte, que es lo unico que se quiere medir.
        assert!(
            columns(V1) > 47,
            "la sonda necesita ramas que NO quepan: {} columnas",
            columns(V1)
        );
        let (a, b) = (row_for(V1), row_for(V2));
        assert_ne!(
            a, b,
            "dos ramas distintas de la misma story se dibujan IGUAL: el unico dato \
             que el cuadro marca en rojo deja de decidir nada.\n[{}]\n[{}]",
            a, b
        );
        // Y LO QUE LAS DISTINGUE SE VE: no basta con que difieran en cualquier
        // columna, tiene que verse el sufijo, que es lo que el usuario lee.
        assert!(a.contains("-v1"), "el final de la rama tiene que verse:\n[{}]", a);
        assert!(b.contains("-v2"), "el final de la rama tiene que verse:\n[{}]", b);
        // Y el principio TAMBIEN, que es lo que da contexto: un recorte por el medio
        // que se comiera la cabeza seria el mismo defecto girado.
        assert!(a.contains("feat/project-1234"), "y el principio:\n[{}]", a);
        // El recorte SE MARCA: un valor cortado sin `…` se lee como el valor entero,
        // y aqui eso seria leer una rama que no es la que se va a mergear.
        assert!(a.contains('…'), "el recorte tiene que verse:\n[{}]", a);
        // Y NO SE SALE DEL CUADRO: el recorte por el medio reparte, no ensancha.
        assert!(
            a.matches('║').count() >= 2,
            "la fila de la rama perdio su borde:\n[{}]",
            a
        );
    }

    #[test]
    fn clipping_in_the_middle_keeps_both_ends_and_never_exceeds_its_budget() {
        // LA FUNCION, con el barrido que el test de arriba no puede hacer: aquel ata
        // el USO —que es donde estaba el defecto— y este ata que el recorte no se
        // pase de presupuesto para NINGUN ancho, incluidos los degenerados.
        //
        // Las dos mitades hacen falta: un test que solo midiera la funcion no habria
        // visto que el cuadro seguia llamando a `clip_value`.
        const LONG: &str = "feat/project-1234-add-the-continuous-playback-button-v2";
        // Se barre desde 1: con presupuesto 0 el recorte de siempre (`clip_value`,
        // al que este delega en los anchos degenerados) devuelve el `…` igualmente,
        // y eso es de ANTES de esta ronda y de otro tramo. No se toca aqui, y NO se
        // afirma de paso que este barrido lo cubra: una asercion que empezara en 0
        // estaria midiendo —y tapando— un comportamiento que no es suyo. Ningun
        // `Layout` real da 0 columnas de valor: el cuadro es un porcentaje del area
        // y `CONFIRM_LABEL` ya son 13.
        for budget in 1..=columns(LONG) + 3 {
            let out = clip_middle(LONG, budget);
            assert!(
                columns(&out) <= budget,
                "con presupuesto {} salio de {} columnas: [{}]",
                budget,
                columns(&out),
                out
            );
        }
        // Lo que CABE no se toca: un `…` gratis seria decir que hay mas cuando no lo
        // hay.
        assert_eq!(clip_middle("feat/rm-9", 20), "feat/rm-9");
        // Y con sitio de sobra para repartir, se conservan LOS DOS extremos.
        let out = clip_middle(LONG, 20);
        assert!(out.starts_with("feat/"), "la cabeza: [{}]", out);
        assert!(out.ends_with("-v2"), "y la cola, que es lo que distingue: [{}]", out);
        assert!(out.contains('…'), "y la marca del recorte: [{}]", out);
        // SONDA DE CONTROL: `clip_value` —el recorte de siempre— NO conserva la
        // cola, que es exactamente por lo que `clip_middle` existe. Sin esta sonda,
        // los dos recortes podrian ser el mismo y nadie se enteraria.
        assert!(
            !clip_value(LONG, 20).ends_with("-v2"),
            "si el recorte de siempre ya conservara la cola, `clip_middle` sobraria"
        );
    }

    #[test]
    fn the_merge_confirmation_announces_the_cut_when_it_does_not_fit() {
        // LA SONDA INVERTIDA del punto 6 de arriba: demuestra que el aviso del
        // sobrante PUEDE aparecer, o sea que aquel test mide algo. Sin ella, un
        // cuadro que nunca avisara del recorte pasaria aquel — y por debajo del
        // minimo declarado se caeria en silencio justo la frase que dice que esto
        // no se deshace.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::MergeConfirm(Merge {
            story_key: "PROJECT-1234".into(),
            summary: "Arreglar el reproductor".into(),
            worktree_path: std::path::PathBuf::from("/home/me/x"),
            branch: "feat/project-1234".into(),
            target: crate::orchestrator::done_state_label(),
            unreviewed: false,
            repo: std::path::PathBuf::from("/tmp/r"),
        });
        // Una terminal MAS BAJA del minimo que soportamos.
        let screen = render_board(&a, 80, 12);
        assert!(
            screen.contains("cut off"),
            "un recorte silencioso es peor que no hacer nada:\n{}",
            screen
        );
        // Y el aviso RECUERDA que esto no se deshace, que es lo que se ha caido.
        assert!(
            screen.contains("cannot be undone"),
            "el aviso del sobrante tiene que conservar lo irreversible:\n{}",
            screen
        );
    }

    #[test]
    fn every_merge_message_is_visible_in_the_drawn_status_bar() {
        // EL MISMO CRITERIO QUE `what_ckan_did_is_visible_in_the_drawn_status_bar`,
        // aplicado a los mensajes del merge: se mide la barra DIBUJADA a 80x24 —77
        // columnas MEDIDAS— y no la cadena. Un `contains` sobre el mensaje pasaria
        // con el veredicto en la columna 200.
        use crate::github::{GhError, NotMergeable};
        use crate::orchestrator::MergeError;

        const LONG_KEY: &str = "PROJECT-1234";
        let cases: Vec<(MergeError, &[&str])> = vec![
            (
                MergeError::Closed,
                &["PR closed without merging", "card NOT moved", "reopen it, then m"],
            ),
            (
                MergeError::NotReady {
                    why: NotMergeable::Conflicting,
                },
                &["not merged", "conflicts with the base branch · resolve and push"],
            ),
            (
                MergeError::NotReady {
                    why: NotMergeable::ChecksPending,
                },
                &["not merged", "checks still running · try again when they finish"],
            ),
            (
                MergeError::NotReady {
                    why: NotMergeable::BranchProtected,
                },
                &["not merged", "base branch blocks it · check the PR on GitHub"],
            ),
            // `StillComputing` ENTRA EN LA LISTA, y antes NO estaba: era la cuarta
            // causa de `NotMergeable` y el unico test que miraba la pantalla se
            // saltaba justo la que mas se pasaba de ancho. Medir tres de cuatro es
            // medir la instancia.
            (
                MergeError::NotReady {
                    why: NotMergeable::StillComputing,
                },
                &["not merged", "GitHub is still checking it · try again shortly"],
            ),
            (
                MergeError::Unreadable {
                    source: GhError::ReviewsFailed {
                        detail: "could not resolve to a PullRequest with the branch".into(),
                    },
                },
                &["could not read the PR state", "press m again"],
            ),
            (
                MergeError::Failed {
                    source: GhError::MergeFailed {
                        detail: "GraphQL: Base branch was modified. Review and try again".into(),
                    },
                },
                &["NOT merged", "press m to try again"],
            ),
            // EL DESENLACE AMBIGUO, que es el que no puede ofrecer reintentar.
            (
                MergeError::Failed {
                    source: GhError::TimedOut {
                        what: "pr merge feat/project-1234".into(),
                        secs: 60,
                    },
                },
                &["MERGE UNCONFIRMED", "check GitHub before retrying"],
            ),
            (
                MergeError::Failed {
                    source: GhError::LostChild {
                        what: "pr merge feat/project-1234".into(),
                        source: "No child processes (os error 10)".into(),
                    },
                },
                &["MERGE UNCONFIRMED", "check GitHub before retrying"],
            ),
        ];

        let mut app = board_with_assigned_pane("%260", false);
        for (e, must_show) in cases {
            let msg = format!("{} · {}", LONG_KEY, e);
            app.status = msg.clone();
            let bar = drawn_status_bar(&app);
            assert!(
                columns(bar.trim_end()) <= DRAWN_STATUS_COLS,
                "la barra dibujada mide {} columnas, mas de las {} que hay:\n[{}]",
                columns(bar.trim_end()),
                DRAWN_STATUS_COLS,
                bar
            );
            for needle in must_show {
                assert!(
                    bar.contains(needle),
                    "«{}» no se VE en la barra: el mensaje entero mide {} columnas \
                     y solo se dibujan {}.\nmensaje: {}\nbarra:   [{}]",
                    needle,
                    columns(&msg),
                    DRAWN_STATUS_COLS,
                    msg,
                    bar
                );
            }
            // Y NINGUNA instruccion que contradiga al veredicto: es la misma
            // comprobacion que en el test de la publicacion, y aqui vale MAS
            // —seguirla pediria un SEGUNDO merge sobre el mismo Pull Request—.
            if bar.contains("check GitHub before retrying") {
                let lower = msg.to_lowercase();
                assert!(
                    !lower.contains("try again"),
                    "el veredicto manda comprobar y el texto manda reintentar: {}",
                    msg
                );
                assert!(
                    !lower.contains("press "),
                    "un desenlace ambiguo no nombra ninguna tecla de reintento: {}",
                    msg
                );
            }
        }
    }

    #[test]
    fn every_not_mergeable_reason_and_its_instruction_are_visible() {
        // LOS CUATRO MENSAJES DE `NotMergeable`, ENTEROS, EN LA PANTALLA DIBUJADA.
        //
        // # El defecto que cierra
        //
        // Estos mensajes son de TAMANO FIJO —lo dice su propio doc— asi que no hay
        // campo libre detras que ceda: lo que se pasa de ancho se come LA
        // INSTRUCCION, que es lo unico accionable. MEDIDO antes del arreglo, con
        // `PROJECT-1234`:
        //
        //   82 col · conflicts with the base branch · resolve them and│  <- sin `push`
        //   78 col · the base branch blocks it · check the PR on GitHu│  <- sin `b`
        //   79 col · GitHub is still checking it · try again in a mome│  <- sin `nt`
        //   77 col · checks still running · try again when they finish│  <- cabia
        //
        // # Por que este test y no el que ya habia
        //
        // Porque aquel usaba como needle LA CAUSA A SECAS, asi que mutar la cola a
        // `"resolve them and PULSA Z"` lo dejaba en verde: un test que mide media
        // frase no ata la otra media. Aqui el needle es EL MENSAJE ENTERO sacado del
        // `Display` de produccion —no un literal copiado— y la poblacion sale de
        // `all_not_mergeable`, que no puede quedarse corta sin romper la
        // compilacion. La clase, no la instancia.
        use crate::orchestrator::tests::all_not_mergeable;
        use crate::orchestrator::MergeError;

        let mut app = board_with_assigned_pane("%260", false);
        let mut checked = 0usize;
        for why in all_not_mergeable() {
            // El mensaje se compone como lo compone `app::run_merge`, con la clave
            // larga delante: es el peor caso real.
            let msg = format!("PROJECT-1234 · {}", MergeError::NotReady { why });
            app.status = msg.clone();
            let bar = drawn_status_bar(&app);
            // 1. LA INSTRUCCION SE VE ENTERA. Se saca del `Display` del enum, que
            //    es lo que produccion pinta: mutar la cola de CUALQUIERA de los
            //    cuatro cambia este needle y mata este test.
            let full = why.to_string();
            let (_, instruction) = full
                .split_once(" · ")
                .unwrap_or_else(|| panic!("{:?} no lleva instruccion: {}", why, full));
            assert!(
                bar.contains(instruction),
                "la INSTRUCCION de {:?} no se ve en la barra dibujada.\n\
                 mensaje ({} columnas): {}\nbarra ({} columnas): [{}]",
                why,
                columns(&msg),
                msg,
                columns(bar.trim_end()),
                bar
            );
            // 2. Y EL MENSAJE ENTERO CABE: no es que la instruccion se vea de
            //    milagro empujando al veredicto fuera, es que los dos caben.
            assert!(
                bar.contains(&full),
                "{:?} no cabe entero: mide {} columnas y solo se dibujan {}.\n\
                 mensaje: {}\nbarra:   [{}]",
                why,
                columns(&msg),
                DRAWN_STATUS_COLS,
                msg,
                bar
            );
            checked += 1;
        }
        assert_eq!(checked, 4, "las cuatro causas, no tres");

        // SONDA DE CONTROL: una instruccion que NO cabe TIENE que hacer fallar la
        // comprobacion de arriba. Sin ella, una barra que lo contuviera todo —o un
        // `drawn_status_bar` roto que devolviera la pantalla entera— pasaria el test
        // sin medir nada.
        app.status = format!(
            "PROJECT-1234 · not merged · {}",
            "x".repeat(DRAWN_STATUS_COLS)
        );
        let bar = drawn_status_bar(&app);
        assert!(
            !bar.contains(&"x".repeat(DRAWN_STATUS_COLS)),
            "esta sonda existe para demostrar que la barra CORTA, o sea que las \
             comprobaciones de arriba pueden fallar:\n[{}]",
            bar
        );
    }

    #[test]
    fn the_help_describes_the_merge_the_way_the_code_implements_it() {
        // UN DOC QUE DESCRIBE UN MECANISMO QUE EL CODIGO NO IMPLEMENTA ES UN
        // DEFECTO, y la ayuda es el doc mas caro del proyecto porque lo lee el
        // usuario. Este test la ata a las DOS fuentes que puede contradecir: las
        // constantes de las marcas y el mapeo de `main.rs`.
        //
        // El defecto que cierra: la ayuda decia «Only m merges; any other key
        // cancels» y despues del arreglo la que acepta es `y`, o sea que la
        // instruccion habria mandado pulsar la tecla que CANCELA. Nada lo habria
        // detectado.

        // 1. LAS MARCAS QUE LA AYUDA NOMBRA SON LAS QUE SE PINTAN. Contra la
        //    constante, no contra un literal copiado: cambiar el texto en su
        //    definicion tiene que romper esto o la ayuda se queda describiendo una
        //    marca que ya no existe.
        for mark in [
            MERGE_UNCONFIRMED_MARK,
            MERGED_MARK,
            APPROVED_MARK,
            CHANGES_MARK,
            POLLING_STOPPED_MARK,
            // La del despliegue preparado entra en la lista por la MISMA razon que
            // las otras cinco, y este ciclo enseño por que hacia falta: al cambiar su
            // texto, la ayuda se quedo describiendo `⚑ deploy ready` —la redaccion
            // que el arreglo RETIRO por leerse como "ya esta"— y nada lo detectaba.
            // *Una marca que la ayuda explica con otro texto es peor que una sin
            // explicar*: manda a buscar algo que no se pinta.
            DEPLOY_READY_MARK,
        ] {
            assert!(
                JIRA_HELP.contains(mark),
                "la ayuda no nombra la marca `{}`, o la nombra con otro texto: una \
                 marca que la ayuda no explica es una marca que el usuario no sabe \
                 leer",
                mark
            );
        }

        // 2. LA TECLA QUE LA AYUDA DICE QUE CONFIRMA ES LA QUE `main.rs` ACEPTA.
        let merge_arm = include_str!("main.rs")
            .split("Mode::MergeConfirm(m) => match k.code {")
            .nth(1)
            .and_then(|s| s.split("_ =>").next())
            .expect("el brazo `MergeConfirm` tiene que existir en main.rs");
        assert!(
            JIRA_HELP.contains("Only y confirms"),
            "la ayuda tiene que decir cual es la tecla que ACEPTA"
        );
        assert!(
            merge_arm.contains("KeyCode::Char('y')"),
            "la ayuda dice que confirma `y` y `main.rs` no la acepta:\n{}",
            merge_arm
        );
        // 3. Y NO afirma que la acepte `m`, que es lo que decia antes y era la
        //    instruccion mas cara posible: mandaria a repetir la tecla que abre.
        assert!(
            !JIRA_HELP.contains("Only m merges"),
            "la ayuda no puede decir que `m` acepta: `m` la ABRE, y repetirla cancela"
        );
        assert!(
            !merge_arm.contains("KeyCode::Char('m')"),
            "y el codigo tampoco puede aceptarla:\n{}",
            merge_arm
        );
    }

    /// Las teclas de UNA letra que un texto de barra anuncia, en el orden en que
    /// las anuncia. `[s]tart` y `[←→↑↓] nav` conviven, asi que se cogen solo los
    /// `[x]` de UN caracter ASCII: las flechas no son teclas de `KeyCode::Char`,
    /// y `[1-9]`, `[J/K]` y `[enter]` tampoco caben en un `Char` suelto.
    fn announced_keys(text: &str) -> Vec<char> {
        text.split('[')
            .skip(1)
            .filter_map(|s| s.split_once(']'))
            .map(|(k, _)| k)
            .filter(|k| k.chars().count() == 1)
            .filter_map(|k| k.chars().next())
            .filter(|c| c.is_ascii())
            .collect()
    }

    /// El brazo de `main.rs` que ata las teclas de un tablero. Buscarlas en el
    /// fichero entero daria por buena una tecla atada SOLO en el otro tablero,
    /// que es otro juego.
    fn key_arm(func: &str) -> &'static str {
        include_str!("main.rs")
            .split(func)
            .nth(1)
            .and_then(|s| s.split("\nfn ").next())
            .unwrap_or_else(|| panic!("`{}` tiene que existir en main.rs", func))
    }

    #[test]
    fn every_key_the_jira_board_names_really_exists() {
        // LA TECLA QUE SE NOMBRA TIENE QUE EXISTIR, y esto lo comprueba contra la
        // FUENTE —`main.rs`— y no contra una lista escrita a mano, que seria un
        // literal copiado que no ata nada.
        //
        // El defecto que cierra es el `Press p` de T12b, que costo un ciclo entero:
        // un mensaje mandaba pulsar una tecla que no estaba atada.
        //
        // CUBRE LAS DOS BARRAS, y antes solo cubria la de Jira. Eso es lo que dejo
        // decaer en silencio la de tmux hasta perder `[?]` y `[q]` con el estado
        // mas corto que existe: **la clase, no la instancia**. La de tmux ata
        // ademas mas teclas —crea prompts, mueve swimlanes— asi que un test que
        // solo mira la de Jira deja fuera justo la barra mas cargada.
        let boards: [(&str, &str, &str, App); 2] = [
            (
                "jira",
                "fn on_jira_board_key",
                JIRA_BOARD_KEYS,
                board_with_assigned_pane("%260", false),
            ),
            (
                "tmux",
                "fn on_tmux_board_key",
                TMUX_BOARD_KEYS,
                tmux_board(),
            ),
        ];

        for (name, func, constant, mut app) in boards {
            let bound = key_arm(func);

            // 1. LAS TECLAS SE LEEN DE LA BARRA DIBUJADA, no de una lista escrita
            //    a mano: eso ata TODAS las que la barra anuncia, incluidas las que
            //    alguien añada despues. Se relacionan DOS fuentes independientes
            //    —lo que el usuario LEE y lo que el binario HACE— en vez de
            //    comparar una consigo misma.
            app.status = "ready".into();
            let bar = drawn_status_bar(&app);
            let drawn = announced_keys(&bar);
            assert!(
                !drawn.is_empty(),
                "la barra dibujada de `{}` no declaro ninguna tecla: si el parseo se \
                 rompe, este test pasa sin medir nada.\nbarra: [{}]",
                name,
                bar
            );
            for c in &drawn {
                assert!(
                    bound.contains(&format!("KeyCode::Char('{}')", c)),
                    "la BARRA de `{}` anuncia `{}` y `main.rs` NO la ata: una \
                     instruccion que no funciona es peor que ninguna.\nbarra: {}",
                    name,
                    c,
                    bar
                );
            }

            // 2. Y TAMBIEN LAS QUE LA BARRA NO LLEGA A PINTAR. La barra corta por
            //    la derecha, asi que leer solo lo dibujado deja SIN RED todo lo que
            //    va detras del corte: ahi es donde una tecla inventada pasaria
            //    desapercibida justo hasta que un estado corto la sacara a la luz.
            for c in announced_keys(constant) {
                assert!(
                    bound.contains(&format!("KeyCode::Char('{}')", c)),
                    "la barra de `{}` NOMBRA `{}` —aunque el estado la corte— y \
                     `main.rs` no la ata:\n{}",
                    name,
                    c,
                    constant
                );
            }

            // 3. SONDA DE CONTROL: una tecla que NO existe tiene que hacer fallar
            //    las comprobaciones de arriba. Sin esto, un `bound` vacio las
            //    pasaria todas.
            assert!(
                !bound.contains("KeyCode::Char('z')"),
                "`z` no esta atada en `{}`, y esta sonda existe para demostrar que \
                 las comprobaciones de arriba pueden fallar",
                func
            );
        }

        // Y LAS TECLAS DE ESTE CICLO SIGUEN ANUNCIADAS. La comprobacion de arriba
        // relaciona barra y codigo, pero pasaria con una barra VACIA: esto ata que
        // el repertorio no se ha encogido al reordenarlo.
        for (name, constant, must) in [
            ("jira", JIRA_BOARD_KEYS, &['?', 'q', 's', 'p', 'm', 'c', 'r', 'd', 'w'][..]),
            ("tmux", TMUX_BOARD_KEYS, &['?', 'q', 's', 'c', 'n', 'e', 'd', 'y', 'R', 'r'][..]),
        ] {
            let named = announced_keys(constant);
            for k in must {
                assert!(
                    named.contains(k),
                    "la barra de `{}` dejo de nombrar `{}`: el arreglo cambia el \
                     ORDEN, no el repertorio.\n[{}]",
                    name,
                    k,
                    constant
                );
            }
        }
    }

    // ---- T14b: el cuadro de la limpieza y la ayuda con scroll ---------------

    /// La ruta REAL de un worktree del usuario, medida sobre su maquina: el repo
    /// vive bajo `~/me/`, y el worktree es su hermano. Es la que hay que usar para
    /// medir anchos — no una corta de fixture, que probaria el caso mas facil.
    const REAL_WORKTREE_PATH: &str = "/home/ubuntu/me/revolucionmusic.com-rm-9";

    fn cleanup_mode(path: &str, changes: Option<usize>) -> crate::app::Cleanup {
        crate::app::Cleanup {
            story_key: "RM-9".into(),
            summary: "Arreglar el reproductor de audio en Safari".into(),
            repo: std::path::PathBuf::from("/home/ubuntu/me/revolucionmusic.com"),
            worktree_path: std::path::PathBuf::from(path),
            branch: "feat/rm-9".into(),
            changes,
        }
    }

    #[test]
    fn the_cleanup_confirmation_shows_the_exact_path_at_80x24() {
        // EL CLICK-PATH MEDIDO EN LA PANTALLA DIBUJADA, que es lo unico que prueba
        // que el usuario LEE la ruta: un texto que no se renderiza no existe, y el
        // modelo puede llevar la ruta correcta y la pantalla no ensenarla.
        //
        // A 80x24, que es el minimo declarado y donde ckan vive de verdad: dentro
        // de tmux los panes son estrechos por definicion.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(REAL_WORKTREE_PATH, Some(0)));
        let screen = render_board(&a, 80, 24);

        // LA RUTA EXACTA, ENTERA, LEIDA DE LA PANTALLA. Sin recortar: es lo que se
        // va a destruir, y una ruta a medias no deja detectar que ckan apunta al
        // sitio equivocado — que es justo para lo que el usuario la lee.
        assert!(
            screen.contains(REAL_WORKTREE_PATH),
            "la ruta EXACTA tiene que verse entera a 80x24:\n{}",
            screen
        );
        // La tecla que el cuadro ANUNCIA es la que `main.rs` ACEPTA, extraida del
        // dibujado y comparada con la FUENTE. Es el mismo par de fuentes
        // independientes que ata el cuadro del merge: lo que el usuario LEE contra
        // lo que el binario HACE.
        let box_row = screen
            .lines()
            .find(|l| l.contains("\u{255a}"))
            .expect("el pie del cuadro de la limpieza tiene que estar dibujado");
        let announced = box_row
            .split_once('[')
            .and_then(|(_, r)| r.split_once(']'))
            .map(|(k, _)| k.to_string())
            .unwrap_or_else(|| panic!("el cuadro no anuncia ninguna tecla:\n[{}]", box_row));
        assert_eq!(announced.chars().count(), 1, "[{}]", box_row);
        let arm = include_str!("main.rs")
            .split("Mode::CleanupConfirm(c) => match k.code {")
            .nth(1)
            .and_then(|s| s.split("_ =>").next())
            .expect("el brazo `CleanupConfirm` tiene que existir en main.rs");
        assert!(
            arm.contains(&format!("KeyCode::Char('{}')", announced)),
            "el CUADRO anuncia `{}` y `main.rs` NO la acepta:\ncuadro: [{}]\nmain.rs:{}",
            announced,
            box_row,
            arm
        );
        // SONDA DE CONTROL: una tecla que el brazo NO ata tiene que fallarlo. Sin
        // esto, un `arm` vacio pasaria con cualquier tecla.
        assert!(
            !arm.contains("KeyCode::Char('z')"),
            "esta sonda demuestra que la comprobacion de arriba puede fallar:\n{}",
            arm
        );
        // LA CONFIRMACION NO SE ACEPTA CON LA TECLA QUE LA ABRE: con `w` aqui, `ww`
        // de una tecleada borraria un directorio sin pintar un solo frame. Es la
        // leccion que el cuadro del merge ya pago.
        assert!(
            !arm.contains("KeyCode::Char('w')"),
            "`w` ABRE el cuadro; aceptarlo con ella no confirma nada:\n{}",
            arm
        );
        // Y la frase que dice que esto no se deshace, TAMBIEN dibujada.
        assert!(
            screen.contains("cannot be undone"),
            "el aviso de irreversibilidad tiene que verse:\n{}",
            screen
        );
    }

    #[test]
    fn the_cleanup_confirmation_reads_the_number_and_refuses_when_dirty() {
        // EL NUMERO, LEIDO DE LA PANTALLA: el usuario pidio leer «3», no «hay
        // cambios». Y con trabajo dentro el cuadro NO invita a confirmar: dice que
        // NO va a pasar nada, porque eso es lo que ocurre.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(REAL_WORKTREE_PATH, Some(3)));
        let screen = render_board(&a, 80, 24);

        assert!(
            screen.contains("3 uncommitted changes"),
            "el NUMERO tiene que verse, con su palabra:\n{}",
            screen
        );
        assert!(
            screen.contains(REAL_WORKTREE_PATH),
            "y la ruta, tambien en el caso sucio:\n{}",
            screen
        );
        assert!(
            screen.contains("will NOT remove"),
            "el cuadro tiene que decir que NO va a borrar: no es un aviso mas \
             fuerte, es una negativa:\n{}",
            screen
        );
        // Y NO OFRECE `[y] remove`: prometer una tecla que no va a hacer nada es
        // una instruccion que no funciona, que es peor que ninguna.
        assert!(
            !screen.contains("[y] remove"),
            "sobre una negativa no se puede anunciar la tecla que aceptaria:\n{}",
            screen
        );
        // SONDA DE CONTROL: sobre uno LIMPIO si se anuncia. Sin ella, un cuadro que
        // no anunciara nunca la tecla pasaria la asercion de arriba.
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(REAL_WORKTREE_PATH, Some(0)));
        assert!(
            render_board(&a, 80, 24).contains("[y] remove"),
            "sonda: sobre un worktree limpio la tecla SI se ofrece"
        );

        // Y EL SINGULAR NO LLEVA `s`: una `s` de mas queda descuidada justo en el
        // mensaje que mas se lee.
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(REAL_WORKTREE_PATH, Some(1)));
        let one = render_board(&a, 80, 24);
        assert!(one.contains("1 uncommitted change"), "{}", one);
        assert!(!one.contains("1 uncommitted changes"), "{}", one);
    }

    #[test]
    fn a_worktree_whose_state_is_unknown_never_reads_as_clean() {
        // "NO SE PUDO SABER" NO ES "NO HAY NADA", y el cuadro tiene que decirlo con
        // sus palabras: colapsarlo en `clean` invitaria a borrar sobre algo que
        // nadie ha mirado.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(REAL_WORKTREE_PATH, None));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("unknown"),
            "la ignorancia se dice:\n{}",
            screen
        );
        assert!(
            !screen.contains("clean"),
            "y NUNCA se lee como limpio:\n{}",
            screen
        );
        assert!(
            !screen.contains("[y] remove"),
            "ni se ofrece la tecla que borraria:\n{}",
            screen
        );
    }

    #[test]
    fn a_very_long_worktree_path_is_clipped_in_the_middle_and_never_by_bytes() {
        // UN RECORTE SE HACE POR COLUMNAS, y POR EL MEDIO: lo que distingue un
        // worktree de otro de la misma story esta AL FINAL (`…-rm-9` contra
        // `…-rm-90`), asi que un recorte por la cola dibujaria dos rutas identicas
        // — y seria justo el dato que decide si el usuario acepta.
        let long = "/home/ubuntu/work/proyectos/muy/larga/de/verdad/revolucionmusic.com-rm-9";
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(long, Some(0)));
        let screen = render_board(&a, 80, 24);
        assert!(
            !screen.contains(long),
            "sonda: esta ruta TIENE que no caber, o el test no mide el recorte"
        );
        // LA COLA SOBREVIVE, que es la mitad que decide.
        assert!(
            screen.contains("-rm-9"),
            "el final de la ruta es lo que la distingue y no puede perderse:\n{}",
            screen
        );
        // Y EL PRINCIPIO TAMBIEN: sin el no se sabe de que arbol se habla.
        assert!(
            screen.contains("/home/ubuntu"),
            "y el principio dice de que arbol se habla:\n{}",
            screen
        );
        // Y NADA se sale del cuadro: cada fila cabe en su ancho.
        for line in screen.lines() {
            assert!(
                line.chars().count() <= 80,
                "una fila se salio de las 80 columnas: [{}]",
                line
            );
        }

        // CON UNA RUTA NO ASCII, que es donde un recorte por BYTES parte un
        // caracter por la mitad y dibuja basura.
        let acentos = "/home/ubuntu/work/proyectos/muy/larga/de/verdad/reproducción-música-rm-9";
        a.mode = crate::app::Mode::CleanupConfirm(cleanup_mode(acentos, Some(0)));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("-rm-9"),
            "con acentos la cola tiene que sobrevivir igual:\n{}",
            screen
        );
    }

    // ---- La ayuda: scroll, indicador, y el texto que ahora SI se alcanza ----

    /// La ayuda dibujada a 80x24 con un offset dado, tal y como la ve el usuario.
    ///
    /// Entra por `crate::on_key` —el despachador de verdad— y no fijando el campo
    /// a mano: si el usuario pulsa una tecla, el test pulsa la tecla. Con el campo
    /// puesto a mano, borrar el mapeo de `j`/`k` de `main.rs` dejaria esto verde.
    fn help_screen_after(app: &mut App, presses: usize) -> String {
        for _ in 0..presses {
            crate::on_key(
                app,
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('j'),
                    crossterm::event::KeyModifiers::NONE,
                ),
            );
        }
        drawn_screen(app, 80, 24)
    }

    /// Un tablero de Jira con la ayuda ABIERTA y el alto visible ya fijado, como
    /// lo deja el bucle de `main.rs` antes de dibujar.
    fn help_open() -> App {
        let mut a = board_with_assigned_pane("%260", true);
        a.help_viewport = help_viewport_for_terminal(24, 80);
        a.open_help();
        a
    }

    #[test]
    fn every_line_of_the_help_is_reachable_by_scrolling_at_80x24() {
        // EL TEST QUE MATA EL DEFECTO ENTERO, Y POR ESO CIERRA TAMBIEN T09g.
        //
        // T09g estaba anotado como «la seccion REVIEWS de la ayuda es inalcanzable
        // a 80x24». Eso es UNA seccion; el defecto es que `JIRA_HELP` mide ~320
        // lineas dentro de un cuadro de ~16 filas SIN SCROLL, o sea que la inmensa
        // mayoria del texto no se dibujaba NUNCA. Un texto que no se renderiza no
        // existe, y aqui no era una linea cortada: eran trescientas que no llegaban.
        //
        // Asi que no se comprueba una seccion: SE CUENTAN LAS LINEAS y se barre
        // hasta el final, comprobando que TODAS aparecen. Un test que fijara una
        // poblacion —«que se vea REVIEWS»— no cubriria el peor caso; hay que barrer
        // hasta el tope.
        let mut a = help_open();
        let total = help_line_count(&a.source);
        assert!(
            total > 200,
            "sonda del fixture: la ayuda de Jira tiene que ser larga de verdad, y \
             son {} lineas",
            total
        );

        // TODO lo dibujado, barriendo linea a linea hasta el final.
        let mut seen = String::new();
        seen.push_str(&drawn_screen(&a, 80, 24));
        for _ in 0..total {
            seen.push('\n');
            seen.push_str(&help_screen_after(&mut a, 1));
        }

        // Y AHORA SE COMPRUEBAN TODAS. Se comparan por su contenido RECORTADO al
        // ancho del cuadro: una linea mas ancha que el interior se dibuja cortada,
        // y exigir la linea entera mediria el ancho y no el alcance.
        let inner_w = 46usize;
        let mut missing: Vec<&str> = Vec::new();
        for line in help_text(&a.source).lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let needle: String = t.chars().take(inner_w.min(t.chars().count())).collect();
            let needle = needle.trim_end();
            if !seen.contains(needle) {
                missing.push(line);
            }
        }
        assert!(
            missing.is_empty(),
            "{} de {} lineas de la ayuda NO se alcanzan NI HACIENDO SCROLL HASTA EL \
             FINAL a 80x24. Un texto que no se renderiza no existe.\nLas primeras: \
             {:?}",
            missing.len(),
            total,
            &missing[..missing.len().min(8)]
        );
    }

    #[test]
    fn the_reviews_section_is_reachable_at_80x24() {
        // T09g EXPLICITO: la seccion REVIEWS, leida de la PANTALLA DIBUJADA.
        //
        // Va aparte del barrido de arriba a proposito: aquel mide la CLASE —todas
        // las lineas— y este la INSTANCIA que el defecto nombraba. Si alguien
        // relajara el barrido, esto seguiria fallando.
        let mut a = help_open();

        // SONDA DE CONTROL: sin scroll NO se ve. Sin esta mitad, una ayuda que
        // cupiera entera pasaria el test sin que el scroll hiciera nada.
        assert!(
            !drawn_screen(&a, 80, 24).contains(" REVIEWS"),
            "sonda: la seccion REVIEWS tiene que estar fuera de pantalla al abrir, \
             que es el defecto que T09g anoto"
        );

        let total = help_line_count(&a.source);
        let mut found = false;
        for _ in 0..total {
            if help_screen_after(&mut a, 1).contains(" REVIEWS") {
                found = true;
                break;
            }
        }
        assert!(
            found,
            "la seccion REVIEWS tiene que poder LEERSE en pantalla haciendo scroll: \
             es T09g, y es el mismo defecto que el barrido de arriba"
        );
    }

    #[test]
    fn the_help_says_where_you_are_and_the_indicator_moves() {
        // CON INDICADOR DE POSICION: sin el, el usuario no sabe que hay mas — que
        // es el defecto original en su version reducida.
        let mut a = help_open();
        let top = drawn_screen(&a, 80, 24);
        assert!(
            top.contains("0%"),
            "al abrir, el indicador dice que estas al principio:\n{}",
            top
        );
        assert!(
            top.contains("[j/k] scroll"),
            "y nombra la tecla, que es lo que el usuario todavia no sabe:\n{}",
            top
        );

        // Y CAMBIA AL HACER SCROLL. Es lo que distingue un indicador de una
        // etiqueta fija: sin esta mitad, un `0%` cableado pasaria la de arriba.
        let moved = help_screen_after(&mut a, 20);
        assert!(
            !moved.contains(" 0% "),
            "el indicador tiene que MOVERSE al hacer scroll:\n{}",
            moved
        );

        // Y AL FINAL DICE QUE ES EL FINAL, que es la otra mitad de "saber si hay
        // mas": un porcentaje alto no dice si queda algo.
        let total = help_line_count(&a.source);
        let end = help_screen_after(&mut a, total);
        assert!(
            end.contains("end"),
            "al llegar abajo el indicador tiene que decirlo:\n{}",
            end
        );
        assert!(
            !end.contains("[j/k] scroll"),
            "y dejar de ofrecer lo que ya no lleva a ningun sitio:\n{}",
            end
        );
    }

    #[test]
    fn the_help_scroll_stops_at_the_end_and_at_the_top() {
        // EL SCROLL ESTA ACOTADO POR LAS DOS PUNTAS. Sin la cota de abajo, `j`
        // subiria el offset para siempre y el usuario acabaria mirando un cuadro
        // VACIO con un indicador afirmando que hay mas.
        let mut a = help_open();
        let total = help_line_count(&a.source);
        // Muy pasado del final a proposito.
        let end = help_screen_after(&mut a, total * 2);
        // LA ULTIMA LINEA DEL TEXTO SIGUE DIBUJADA: es la definicion de "el scroll
        // para donde tiene que parar".
        let last = help_text(&a.source)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .next_back()
            .expect("la ayuda tiene lineas");
        let needle: String = last.trim().chars().take(30).collect();
        assert!(
            end.contains(needle.trim_end()),
            "pasado el final, la ultima linea tiene que seguir en pantalla y no un \
             cuadro vacio:\n{}",
            end
        );

        // Y `k` VUELVE ARRIBA, sin pasarse por debajo de cero.
        for _ in 0..(total * 2) {
            crate::on_key(
                &mut a,
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('k'),
                    crossterm::event::KeyModifiers::NONE,
                ),
            );
        }
        let top = drawn_screen(&a, 80, 24);
        assert!(
            top.contains("JIRA BOARD") && top.contains("0%"),
            "`k` de sobra tiene que dejar la ayuda por el principio:\n{}",
            top
        );
        assert_eq!(a.help_scroll, 0, "y el offset en cero, sin desbordarse");
    }

    #[test]
    fn reopening_the_help_starts_at_the_top() {
        // CERRAR DESPLAZADA Y VOLVER A ABRIR EMPIEZA POR EL PRINCIPIO. Si el offset
        // se quedara pegado, lo que no se renderizaria seria el PRINCIPIO — el
        // mismo defecto por la otra punta.
        let mut a = help_open();
        let _ = help_screen_after(&mut a, 40);
        assert!(a.help_scroll > 0, "sonda: la ayuda quedo desplazada");
        // Se cierra y se vuelve a abrir POR LA TECLA, que es lo que hace el usuario.
        for c in ['q', '?'] {
            crate::on_key(
                &mut a,
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char(c),
                    crossterm::event::KeyModifiers::NONE,
                ),
            );
        }
        assert!(matches!(a.mode, crate::app::Mode::Help), "y vuelve a abrirse");
        assert_eq!(a.help_scroll, 0, "por el principio");
        assert!(drawn_screen(&a, 80, 24).contains("0%"));
    }

    #[test]
    fn the_help_names_w_and_w_really_exists() {
        // LA TECLA QUE LA AYUDA NOMBRA TIENE QUE EXISTIR, atado contra `main.rs`
        // igual que `[y] merge` en T14. Es el precedente del `Press p` de T12b: un
        // texto mandando pulsar una tecla que no estaba atada.
        assert!(
            JIRA_HELP.contains("\n   w   "),
            "la ayuda tiene que nombrar `w` en su lista de teclas"
        );
        assert!(
            JIRA_HELP.contains("CLEANING UP"),
            "y explicar que hace, no solo nombrarla"
        );
        let jira_keys = include_str!("main.rs")
            .split("fn on_jira_board_key")
            .nth(1)
            .and_then(|s| s.split("\nfn ").next())
            .expect("`on_jira_board_key` tiene que existir");
        assert!(
            jira_keys.contains("KeyCode::Char('w')"),
            "la ayuda nombra `w` y `main.rs` no la ata:\n{}",
            jira_keys
        );
        // SONDA DE CONTROL: una tecla que NO existe tiene que fallar la
        // comprobacion de arriba.
        assert!(
            !jira_keys.contains("KeyCode::Char('z')"),
            "esta sonda demuestra que la comprobacion puede fallar"
        );

        // Y LO QUE LA AYUDA PROMETE ES LO QUE EL CODIGO HACE: las dos negativas de
        // git, contra el fuente de `worktree.rs`.
        assert!(
            JIRA_HELP.contains("--force"),
            "la ayuda explica que el worktree se quita SIN --force"
        );
        assert!(
            JIRA_HELP.contains("-d and never -D"),
            "y que la rama va con -d"
        );
        let cleanup = include_str!("worktree.rs")
            .split("pub fn remove_for_key")
            .nth(1)
            .and_then(|s| s.split("\n/// La razon que git dio").next())
            .expect("`remove_for_key` tiene que existir");
        let code: String = cleanup
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("--force") && !code.contains("\"-D\""),
            "la ayuda promete dos negativas de git que el codigo tiene que \
             mantener:\n{}",
            code
        );
        // Y LA REMOTA: la ayuda lo promete y el codigo no la nombra.
        assert!(
            JIRA_HELP.contains("REMOTE BRANCH IS NEVER TOUCHED"),
            "la ayuda promete que la rama remota no se toca"
        );
        assert!(
            !code.contains("push"),
            "y el codigo no puede empujar nada:\n{}",
            code
        );
    }

    #[test]
    fn the_help_no_longer_claims_the_worktree_is_always_left_alone() {
        // UN DOC QUE DESCRIBE UN MECANISMO QUE EL CODIGO YA NO IMPLEMENTA ES UN
        // DEFECTO. La ayuda decia «THE WORKTREE AND THE BRANCH ARE LEFT ALONE: ckan
        // does not delete directories you may still have work in» como propiedad
        // del producto. Sigue siendo cierto DEL MERGE y ha dejado de serlo de ckan
        // entero: ahora hay una tecla que si los borra.
        assert!(
            !JIRA_HELP.contains("THE WORKTREE AND THE BRANCH ARE LEFT ALONE"),
            "esa frase afirmaba de ckan entero lo que solo es cierto del merge"
        );
        assert!(
            JIRA_HELP.contains("MERGING LEAVES THE WORKTREE AND THE BRANCH ALONE"),
            "lo que sigue siendo cierto —que el MERGE no toca el disco— tiene que \
             seguir dicho: es lo que el usuario necesita saber al pulsar `m`"
        );
        // Y LA PARTE QUE NO SE NEGOCIA: con trabajo dentro, no se borra ni
        // confirmando. Si eso se cayera del codigo, el usuario lo habria leido aqui.
        assert!(
            JIRA_HELP.contains("y\n   does not override it"),
            "la ayuda tiene que decir que `y` NO levanta la negativa"
        );
    }

    #[test]
    fn the_tmux_help_is_scrollable_too_and_plain_ckan_is_unchanged() {
        // `ckan` A SECAS SIGUE IDENTICO en lo que el usuario ve, y su ayuda gana el
        // scroll igual: el defecto —un parrafo que no se dibuja— es el mismo en las
        // dos, y arreglar solo una seria «la instancia, no la clase».
        let mut a = App::empty(scratch_state(), Source::Tmux);
        a.help_viewport = help_viewport_for_terminal(24, 80);
        a.open_help();
        let top = drawn_screen(&a, 80, 24);
        assert!(top.contains("0%"), "la ayuda de tmux tambien indica:\n{}", top);

        let total = help_line_count(&a.source);
        let mut seen = top.clone();
        for _ in 0..total {
            seen.push('\n');
            seen.push_str(&help_screen_after(&mut a, 1));
        }
        // La ultima seccion, que es la que no se alcanzaba.
        assert!(
            seen.contains("Times are counted from when the board starts"),
            "el final de la ayuda de tmux tiene que alcanzarse con scroll"
        );
        // Y NINGUNA tecla del tablero de Jira se cuela en la de tmux.
        assert!(
            !TMUX_HELP.contains("merge"),
            "la ayuda de tmux no puede describir teclas que ahi no hacen nada"
        );
    }

    #[test]
    fn no_help_line_is_cut_off_on_the_right() {
        // EL OTRO EJE DEL MISMO DEFECTO, y lo encontro este test al escribirse.
        //
        // El scroll arregla que 300 lineas no lleguen POR ABAJO. Pero MEDIDO a 80
        // columnas, el cuadro daba 48 de interior y la ayuda tiene lineas de hasta
        // 64: ~16 columnas de muchisimas lineas se perdian POR LA DERECHA, en
        // silencio y sin marca. «Un texto que no se renderiza no existe» no dice
        // nada de la direccion, asi que arreglar solo el eje vertical habria sido
        // la instancia y no la clase.
        //
        // Se mide contra el ancho REAL del interior dibujado, no contra un numero
        // escrito a mano.
        let mut a = board_with_assigned_pane("%260", true);
        a.help_viewport = help_viewport_for_terminal(24, 80);
        a.open_help();
        let screen = drawn_screen(&a, 80, 24);
        let inner_w = screen
            .lines()
            .filter(|l| l.contains('\u{2551}'))
            .map(|l| {
                l.chars()
                    .skip_while(|c| *c != '\u{2551}')
                    .skip(1)
                    .take_while(|c| *c != '\u{2551}')
                    .count()
            })
            .max()
            .expect("el cuadro de la ayuda tiene que estar dibujado");
        assert_eq!(
            inner_w, HELP_MAX_LINE,
            "el interior del cuadro cambio de ancho: la constante que documenta el \
             limite tiene que cambiar con el"
        );

        // NINGUNA linea de NINGUNA de las dos ayudas puede pasarse.
        for (name, text) in [("JIRA_HELP", JIRA_HELP), ("TMUX_HELP", TMUX_HELP)] {
            for line in text.lines() {
                let w = line.chars().count();
                assert!(
                    w <= inner_w,
                    "esta linea de `{}` mide {} columnas para las {} del cuadro, o \
                     sea que pierde {} por la derecha SIN MARCA:\n[{}]",
                    name,
                    w,
                    inner_w,
                    w - inner_w,
                    line
                );
            }
        }

        // SONDA DE CONTROL: la comprobacion de arriba tiene que poder fallar. Una
        // linea mas larga que el interior la rompe.
        let too_long = "x".repeat(inner_w + 1);
        assert!(
            too_long.chars().count() > inner_w,
            "sonda: asi es como se ve una linea que NO cabe"
        );
    }

    #[test]
    fn the_help_viewport_is_measured_and_not_modelled() {
        // UN MODELO NO ES UNA MEDICION. El reparto por porcentaje de `centered()`
        // NO es monotono —este proyecto ya midio que 24 de alto da MENOS sitio que
        // 23— asi que el alto visible se pregunta al mismo ratatui que dibuja.
        //
        // Aqui se ata que las dos fuentes coinciden: lo que `help_viewport_for_terminal`
        // calcula y lo que el dibujado DE VERDAD deja ver.
        for h in 18..=40u16 {
            let mut a = board_with_assigned_pane("%260", true);
            a.help_viewport = help_viewport_for_terminal(h, 80);
            a.open_help();
            let screen = drawn_screen(&a, 80, h);
            // Las filas del cuadro que llevan texto de la ayuda: entre los bordes.
            let drawn = screen
                .lines()
                .filter(|l| l.contains('\u{2551}'))
                .count();
            assert_eq!(
                a.help_viewport as usize, drawn,
                "a {} de alto el calculo dice {} filas y el dibujado ensena {}: un \
                 modelo que no coincide con la medicion hace que el scroll pare \
                 donde no toca",
                h, a.help_viewport, drawn
            );
        }
    }

    // ---- T14b/H2: la barra es DESCUBRIMIENTO, no CATALOGO -------------------

    /// Un tablero de tmux vacio, para medir SU barra. Es la hermana del de Jira y
    /// tenia el MISMO defecto: cerrar uno solo seria la instancia, no la clase.
    fn tmux_board() -> App {
        App::empty(scratch_state(), Source::Tmux)
    }

    /// Los estados con los que hay que MEDIR la barra, y por que estos.
    ///
    /// EL ERROR QUE TRAJO HASTA AQUI fue medir las teclas A SOLAS contra el
    /// presupuesto de la LINEA ENTERA. `draw_status` compone `" {status} "` +
    /// `" {keys}"`: las teclas COMPARTEN las 77 columnas con el estado, asi que
    /// el presupuesto de las teclas depende del estado y no es una constante.
    /// MEDIDO dibujando:
    ///
    /// ```text
    /// status = "ready"                          -> 69 columnas para las teclas
    /// status = "continuous off · 0:2.1"         -> 52
    /// status = "continuous ON · 0:2.1 — I'll…"  -> 32
    /// ```
    ///
    /// Por eso la lista no es solo el camino feliz: **un test de ancho que solo
    /// mide el caso mas corto no cubre los mensajes largos**, que son los que
    /// dejan a las teclas sin sitio. Los cuatro ultimos son textos REALES de
    /// produccion (`toggle_continuous`, `do_send`, `start_selected`), no
    /// inventados para el test: un estado inventado mide un ancho que el usuario
    /// no ve nunca.
    const BAR_STATUSES: &[&str] = &[
        "ready",
        "continuous off · 0:2.1",
        "continuous ON · 0:2.1 — I'll keep it going",
        "typed into the pane — press Enter there to run it",
        "starting a story needs the Jira board — run ckan --jira",
    ];

    /// El estado MAS CORTO que el producto pinta, y por tanto el que deja MAS
    /// sitio a las teclas: es el estado inicial del tablero. Si una tecla no cabe
    /// con este, no cabe con ninguno.
    const SHORTEST_STATUS: &str = "ready";

    /// Un estado REALISTA, no el mas corto: el que el usuario ve mientras trabaja.
    /// *Mide los anchos con los datos reales del usuario, no con el caso mas
    /// corto* — con este quedan 52 columnas para las teclas, no 69.
    const REALISTIC_STATUS: &str = "continuous off · 0:2.1";

    /// Las columnas que le quedan a las TECLAS con un estado dado, MEDIDAS sobre
    /// la composicion real de `draw_status`: `" {status} "` + `" {keys}"`. O sea
    /// que las teclas empiezan en la columna `1 + status + 1 + 1`.
    ///
    /// Existe porque **medir las teclas a solas contra las 77 de la LINEA ENTERA
    /// ya costo un ciclo**: el presupuesto de las teclas NO es una constante, sale
    /// de restarle el estado a la linea.
    fn key_budget_for(status: &str) -> usize {
        DRAWN_STATUS_COLS.saturating_sub(columns(status) + 3)
    }

    /// LAS TECLAS QUE SE DIBUJAN ENTERAS con el estado mas corto, MEDIDAS sobre la
    /// pantalla. Es el ancho de la barra ATADO A UN NUMERO: si la constante crece,
    /// la cuenta baja y el test de abajo se pone rojo.
    ///
    /// NO es una aspiracion, es lo que HOY se ve — y lo que se ve HOY no incluye
    /// `[v]erify` ni `[w]orktree`, que es el defecto abierto de este ciclo. El
    /// numero esta aqui para que **nadie pueda empeorarlo en silencio** mientras se
    /// decide como arreglarlo: el hueco no se tapa, se acota.
    const JIRA_KEYS_DRAWN_WITH_SHORTEST_STATUS: usize = 7;

    /// Lo mismo para la barra de tmux — *la clase, no la instancia*: este defecto
    /// llego hasta aqui por arreglar una barra y no mirar la hermana.
    const TMUX_KEYS_DRAWN_WITH_SHORTEST_STATUS: usize = 6;

    /// LA ULTIMA TECLA QUE SE DIBUJA ENTERA en cada barra, con el estado mas corto.
    ///
    /// Contar teclas NO BASTA, y lo descubri MIDIENDO: alargar `[s] send` en la
    /// barra de tmux dejaba la cuenta en 6 —la etiqueta crecida seguia cabiendo— y
    /// el test en VERDE. *Comprueba que tu prueba mide*: una cuenta es insensible a
    /// que la barra crezca por dentro del corte.
    ///
    /// Fijar cual es la ultima entera cierra los crecimientos que MUEVEN el corte,
    /// pero NO los cierra todos: la misma mutacion de `[s] send` dejaba tambien
    /// `[c]ont` como ultima. Quien cubre el resto es `KEY_COLUMNS` — **estas tres
    /// medidas se necesitan las tres**, y ninguna sobra.
    // `[c]ont` en jira: al entrar `[p]ublish` delante, la barra empuja y `[r]eload`
    // ya no cabe entero a 80 columnas —se descarta por el final, con la ayuda como
    // red, que es la politica de T14b—. `[d]eploy`, `[v]erify` y `[w]orktree` viven
    // en la ayuda por lo mismo.
    const LAST_KEY_DRAWN: [(&str, &str); 2] = [("jira", "[c]ont"), ("tmux", "[c]ont")];

    /// LAS COLUMNAS QUE MIDE CADA CONSTANTE DE TECLAS, fijadas al valor medido.
    ///
    /// Es la unica medida que NINGUN crecimiento puede esquivar. Las otras dos
    /// —cuantas se dibujan y cual es la ultima— son sensibles al CORTE, y un
    /// crecimiento que se coma justo la holgura sobrante deja las dos igual:
    /// medido, alargar `[s] send` a `[s] send something` mantenia la cuenta en 6
    /// **y** `[c]ont` como ultima. *Comprueba que tu prueba mide*, y cuando no
    /// mide, anade la que si.
    ///
    /// El numero de Jira (97 contra las 69 que deja `ready`) es el defecto abierto
    /// escrito con todas las letras: **28 columnas que no se dibujan**.
    const KEY_COLUMNS: [(&str, usize); 2] = [("jira", 107), ("tmux", 141)];

    /// Las teclas de la barra que la PANTALLA dibuja ENTERAS, con su etiqueta. Se
    /// cuenta sobre el texto dibujado y no sobre la constante: *un texto que no se
    /// renderiza NO EXISTE*, y la constante no sabe donde corta el marco.
    ///
    /// Un item se da por entero solo si aparece COMPLETO en la barra: asi
    /// `[p]repare` cortado a `[p]r` no cuenta, que es justamente el caso que
    /// destapo el defecto.
    fn keys_drawn_whole(keys: &str, bar: &str) -> usize {
        keys.split("  ")
            .filter(|item| !item.is_empty())
            .filter(|item| bar.contains(*item))
            .count()
    }

    #[test]
    fn the_status_bar_never_draws_fewer_keys_than_it_does_today() {
        // LO QUE ESTE TEST ATA, y lo que NINGUN test ataba antes.
        //
        // `the_discovery_keys_survive_in_both_bars_with_a_long_status` ata que
        // `[?] help` y `[q]uit` SOBREVIVEN —poniendolas las primeras— pero NO ata
        // NADA del ancho de la barra ENTERA. Con eso, la constante puede crecer sin
        // limite y el unico sintoma es que las teclas del final dejan de dibujarse,
        // en silencio y con la suite verde.
        //
        // MEDIDO en este ciclo con el binario recompilado, a 80 columnas y con el
        // estado `ready`: `JIRA_BOARD_KEYS` mide 97 columnas y la linea compuesta
        // 105, contra las 77 que se dibujan. Se pierden `[p]repare` a medias y
        // `[v]erify` y `[w]orktree` ENTERAS — o sea que **la tecla que T16 anade no
        // se ve nunca**. Es el defecto que T14b arreglo, reintroducido.
        //
        // ESTE TEST NO CIERRA ESE DEFECTO: lo ACOTA. Cerrarlo pide una decision de
        // producto que no es del coder —las 9 teclas no caben con etiqueta en las
        // 69 columnas que deja `ready`, ni acortandolas al maximo— y hasta que se
        // tome, lo que no puede pasar es que la cuenta EMPEORE sin que nadie se
        // entere. Se mide en COLUMNAS y sobre la PANTALLA DIBUJADA, con el estado
        // mas corto Y con uno realista.
        for (name, keys, floor, mut app) in [
            (
                "jira",
                JIRA_BOARD_KEYS,
                JIRA_KEYS_DRAWN_WITH_SHORTEST_STATUS,
                board_with_assigned_pane("%260", false),
            ),
            (
                "tmux",
                TMUX_BOARD_KEYS,
                TMUX_KEYS_DRAWN_WITH_SHORTEST_STATUS,
                tmux_board(),
            ),
        ] {
            app.status = SHORTEST_STATUS.to_string();
            let bar = drawn_status_bar(&app);
            let drawn = keys_drawn_whole(keys, &bar);
            assert_eq!(
                drawn, floor,
                "la barra de `{}` dibuja {} teclas enteras con el estado mas corto y \
                 la constante dice {}: si BAJO, alguien alargo la barra y hay teclas \
                 que ya no se ven; si SUBIO, actualiza el numero.\n[{}]",
                name, drawn, floor, bar
            );

            // Y LA LINEA COMPUESTA NUNCA PASA DE LO QUE SE DIBUJA. Es la sonda de
            // que estamos leyendo la PANTALLA: sin esto, un `drawn_status_bar` roto
            // que devolviera la constante entera contaria todas las teclas.
            assert!(
                columns(bar.trim_end()) <= DRAWN_STATUS_COLS,
                "la barra de `{}` mide {} columnas para las {} que hay:\n[{}]",
                name,
                columns(bar.trim_end()),
                DRAWN_STATUS_COLS,
                bar
            );

            // Y CUAL ES LA ULTIMA ENTERA, porque la CUENTA sola es insensible a que
            // la barra crezca por dentro del corte — medido: alargar `[s] send`
            // dejaba la cuenta de tmux en 6 y el test en verde.
            let last = keys
                .split("  ")
                .filter(|item| !item.is_empty())
                .filter(|item| bar.contains(*item))
                .last()
                .unwrap_or("");
            let expected = LAST_KEY_DRAWN
                .iter()
                .find(|(b, _)| *b == name)
                .map(|(_, k)| *k)
                .unwrap_or("");
            assert_eq!(
                last, expected,
                "la ultima tecla entera de la barra de `{}` es «{}» y se esperaba \
                 «{}»: la barra cambio de ancho.\n[{}]",
                name, last, expected, bar
            );

            // Y EL ANCHO DE LA CONSTANTE, en COLUMNAS. Es la medida que no se puede
            // esquivar: cualquier letra que se anada a la barra la mueve, quepa o no
            // quepa en la pantalla.
            let expected_cols = KEY_COLUMNS
                .iter()
                .find(|(b, _)| *b == name)
                .map(|(_, c)| *c)
                .unwrap_or(0);
            assert_eq!(
                columns(keys),
                expected_cols,
                "la barra de `{}` mide {} columnas de teclas y la constante dice {}: \
                 con el estado mas corto solo se dibujan {}.\n[{}]",
                name,
                columns(keys),
                expected_cols,
                key_budget_for(SHORTEST_STATUS),
                keys
            );

            // CON UN ESTADO REALISTA SE DIBUJAN MENOS, no las mismas: *mide con los
            // datos reales del usuario, no con el caso mas corto*. Sin esta segunda
            // medida, el suelo de arriba se leeria como "la barra cabe", que es
            // exactamente la lectura que trajo hasta aqui.
            app.status = REALISTIC_STATUS.to_string();
            let realistic = keys_drawn_whole(keys, &drawn_status_bar(&app));
            assert!(
                realistic < drawn,
                "con el estado realista la barra de `{}` dibuja {} teclas y con el \
                 mas corto {}: un estado mas largo tiene que dejar MENOS sitio",
                name,
                realistic,
                drawn
            );
        }
    }

    #[test]
    fn the_key_budget_shrinks_when_the_status_grows() {
        // SONDA DE CONTROL del test de arriba: hay que demostrar que la medida PUEDE
        // fallar, o "cabe" no significa nada.
        //
        // 1. Una barra UNA COLUMNA mas larga de lo que cabe tiene que NO caber. Sin
        //    esto, un `key_budget_for` que devolviera `usize::MAX` dejaria el test
        //    de arriba pasando con cualquier constante.
        let budget = key_budget_for(SHORTEST_STATUS);
        let fits: String = std::iter::repeat_n('x', budget).collect();
        let over: String = std::iter::repeat_n('x', budget + 1).collect();
        assert!(columns(&fits) <= budget, "sonda: {} columnas caben", budget);
        assert!(
            columns(&over) > budget,
            "sonda: {} columnas NO caben, o la comprobacion de arriba no puede fallar",
            budget + 1
        );

        // 2. Y EL PRESUPUESTO DEPENDE DEL ESTADO, que es el error que costo un
        //    ciclo: las teclas no tienen 77 columnas para ellas solas, comparten la
        //    linea con el estado.
        assert!(
            key_budget_for(REALISTIC_STATUS) < key_budget_for(SHORTEST_STATUS),
            "un estado mas largo tiene que dejar MENOS sitio a las teclas: {} contra {}",
            key_budget_for(REALISTIC_STATUS),
            key_budget_for(SHORTEST_STATUS)
        );

        // 3. LOS ESTADOS SON DE PRODUCCION, atados contra `app.rs` como hace el test
        //    de la cabeza: un literal copiado deja de medir el caso real en cuanto
        //    alguien reescribe el mensaje.
        assert!(
            include_str!("app.rs").contains("continuous off · "),
            "«continuous off · » ya no existe en `app.rs`: este test estaria midiendo \
             el ancho de un estado que el usuario no ve"
        );
    }

    /// COLUMNAS DE ESTADO POR ENCIMA DE LAS CUALES NI LA CABEZA CABE, y hay que
    /// decirlo con el numero real en vez de prometer que se ve siempre.
    ///
    /// La cabeza mide 16 columnas. Con un estado de mas de 59 no queda sitio para
    /// la cabeza ENTERA. Esto NO es un defecto que el orden pueda arreglar: el
    /// estado lleva **lo que ckan HIZO** —a veces el unico rastro de una operacion
    /// irreversible— y la regla del proyecto es que eso va delante y no se
    /// recorta. Lo que el orden arregla es que, mientras quepa ALGO de teclas, lo
    /// que quepa sean `?` y `q`.
    ///
    /// EL 59 ESTA MEDIDO DIBUJANDO, Y NO ES LO QUE DABA MI ARITMETICA. Escribi 58
    /// razonando contra `DRAWN_STATUS_COLS` (77) y el barrido del test de abajo lo
    /// desmintio. La razon, leida de la pantalla:
    ///
    /// ```text
    /// n=59  │ xxx…xxx  [?] help  [q]uit│   <- la cabeza ENTERA, pegada al marco
    /// n=60  │ xxx…xxxx  [?] help  [q]ui│   <- se pierde la `t`
    /// ```
    ///
    /// El interior son 78 columnas —80 del terminal menos los dos `│`— y la linea
    /// gasta `1 + status + 1 + 1 + 16`. `DRAWN_STATUS_COLS` vale 77 y no 78 porque
    /// se midio con el estado SOLO, que ahi pierde su espacio de cierre; con
    /// teclas detras ese espacio es texto y se dibuja. **Aplicar el 77 a esta
    /// cuenta era un numero correcto usado en la poblacion equivocada.**
    const STATUS_COLS_THAT_STILL_SHOW_THE_HEAD: usize = 59;

    #[test]
    fn the_discovery_keys_survive_in_both_bars_with_a_long_status() {
        // EL DEFECTO QUE CIERRA, medido dibujando a 80 columnas ANTES del arreglo:
        //
        //   tmux, status "ready":  … [n]ew [e]dit [d]el  [y]      <- sin [?] ni [q]
        //   jira, status "ready":  … [c]ont  [r]eload  [?] help    <- sin [q]uit
        //
        // O sea que las dos barras cortaban justo las teclas de DESCUBRIMIENTO y de
        // SALIDA, y las cortaban con el estado MAS CORTO que existe. Con uno
        // realista de continuous se perdia ademas casi todo lo demas.
        //
        // Se mide la LINEA COMPUESTA DIBUJADA —no la constante de teclas a solas,
        // que es el error que trajo hasta aqui— y con VARIOS estados, incluido uno
        // largo: es el caso que no se puede fingir.

        // LOS ESTADOS SON DE PRODUCCION, y esto lo ata contra `app.rs` en vez de
        // fiarse del comentario: un literal copiado deja de medir el caso real en
        // cuanto alguien reescribe el mensaje, y el test seguiria verde midiendo
        // un ancho que el usuario ya no ve. Se busca el trozo FIJO de cada
        // `format!` —lo variable es la localizacion del pane, que aqui va con un
        // valor realista (`0:2.1`)— y `ready`, que es el estado inicial y no sale
        // de ningun `format!`, no entra en la comprobacion.
        let produced = include_str!("app.rs");
        for fixed in [
            "continuous off · ",
            " — I'll keep it going",
            "typed into the pane — press Enter there to run it",
            "starting a story needs the Jira board — run ckan --jira",
        ] {
            assert!(
                produced.contains(fixed),
                "«{}» ya no existe en `app.rs`: este test estaria midiendo el ancho \
                 de un mensaje que el usuario no ve",
                fixed
            );
        }

        for (name, mut app) in [
            ("tmux", tmux_board()),
            ("jira", board_with_assigned_pane("%260", false)),
        ] {
            for status in BAR_STATUSES {
                assert!(
                    columns(status) <= STATUS_COLS_THAT_STILL_SHOW_THE_HEAD,
                    "este estado mide {} columnas y por encima de {} no cabe ni la \
                     cabeza: medir con el no diria nada del ORDEN, que es lo que \
                     esta ronda arregla.\n[{}]",
                    columns(status),
                    STATUS_COLS_THAT_STILL_SHOW_THE_HEAD,
                    status
                );
                app.status = (*status).to_string();
                let bar = drawn_status_bar(&app);
                for needle in ["[?] help", "[q]uit"] {
                    assert!(
                        bar.contains(needle),
                        "«{}» NO SE VE en la barra de `{}` con el estado «{}» ({} \
                         columnas de estado dejan {} para las teclas).\nbarra: [{}]",
                        needle,
                        name,
                        status,
                        columns(status),
                        DRAWN_STATUS_COLS.saturating_sub(columns(status) + 3),
                        bar
                    );
                }
                // Y LA LINEA COMPUESTA NUNCA PASA DE LO QUE SE DIBUJA. Es la sonda
                // de que estamos leyendo la PANTALLA y no la cadena de entrada:
                // sin esto, un `drawn_status_bar` roto que devolviera la constante
                // entera pasaria las comprobaciones de arriba sin medir nada.
                assert!(
                    columns(bar.trim_end()) <= DRAWN_STATUS_COLS,
                    "la barra de `{}` mide {} columnas para las {} que hay:\n[{}]",
                    name,
                    columns(bar.trim_end()),
                    DRAWN_STATUS_COLS,
                    bar
                );
            }
        }
    }

    #[test]
    fn the_head_survives_exactly_up_to_the_documented_status_width() {
        // UN NUMERO QUE SE ESCRIBE EN UN DOC-COMMENT HAY QUE MEDIRLO, no deducirlo:
        // un calculo que da el numero correcto por coincidencia se descuadra en
        // silencio al primer cambio. Aqui se BARREN los dos lados del umbral
        // DIBUJANDO, en las DOS barras, asi que si alguien alarga la cabeza o
        // cambia el marco, la constante deja de mentir porque este test la caza.
        //
        // Y ademas es la sonda de que el test de arriba PUEDE fallar: demuestra que
        // existe un ancho donde la cabeza se pierde, o sea que verla no es gratis.
        for (name, mut app) in [
            ("tmux", tmux_board()),
            ("jira", board_with_assigned_pane("%260", false)),
        ] {
            let limit = STATUS_COLS_THAT_STILL_SHOW_THE_HEAD;
            for n in (limit - 3)..=(limit + 3) {
                app.status = "x".repeat(n);
                let bar = drawn_status_bar(&app);
                let head_visible = bar.contains("[?] help  [q]uit");
                assert_eq!(
                    head_visible,
                    n <= limit,
                    "en `{}` con un estado de {} columnas la cabeza {} se ve, y la \
                     constante dice que el limite es {}.\nbarra: [{}]",
                    name,
                    n,
                    if head_visible { "SI" } else { "NO" },
                    limit,
                    bar
                );
            }
        }
    }

    #[test]
    fn both_bars_lead_with_the_same_discovery_head() {
        // LA CLASE, NO LA INSTANCIA: las dos barras empiezan por la MISMA cabeza, y
        // esto lo ata. Sin este test, mover `[?]`/`[q]` en una barra y no en la
        // otra dejaria el defecto abierto en la hermana —que es exactamente como
        // llego hasta aqui— y la suite en verde.
        for (name, keys) in [("tmux", TMUX_BOARD_KEYS), ("jira", JIRA_BOARD_KEYS)] {
            assert!(
                keys.starts_with(BAR_HEAD),
                "la barra de `{}` no empieza por la cabeza de descubrimiento «{}»: \
                 lo que va al final es lo que se descarta.\n[{}]",
                name,
                BAR_HEAD,
                keys
            );
        }
        // SONDA DE CONTROL: la comprobacion de arriba tiene que poder fallar. Una
        // barra que anuncie `[?]` y `[q]` AL FINAL —que es como estaban— no la pasa.
        let old_shape = "[←→↑↓] nav  [s]tart  [?] help  [q]uit";
        assert!(
            !old_shape.starts_with(BAR_HEAD),
            "esta sonda existe para demostrar que la comprobacion de arriba mide: \
             asi era la barra antes del arreglo"
        );
    }

    #[test]
    fn every_key_the_bars_drop_is_in_the_help() {
        // UNA TECLA QUE NO ESTA NI EN LA BARRA NI EN LA AYUDA NO EXISTE PARA EL
        // USUARIO. La decision de producto es que la barra RECUERDA y la ayuda
        // REFERENCIA, asi que descartar por el final solo es aceptable si lo
        // descartado se puede encontrar en la ayuda — y eso se ata aqui, no se
        // confia a que alguien lo recuerde.
        //
        // La poblacion se lee de la CONSTANTE de teclas, no de la barra dibujada:
        // lo que se busca es justamente lo que la barra NO llega a pintar.
        for (name, keys, help) in [
            ("tmux", TMUX_BOARD_KEYS, TMUX_HELP),
            ("jira", JIRA_BOARD_KEYS, JIRA_HELP),
        ] {
            let mut checked = 0usize;
            for key in announced_keys(keys) {
                // La ayuda documenta cada tecla en una fila `   <tecla>   <que hace>`.
                // Se busca ese comienzo de linea y no un `contains` suelto: la letra
                // `s` aparece en cualquier palabra, y un `contains` daria por
                // documentada una tecla que la ayuda no nombra.
                let row = format!("\n   {} ", key);
                assert!(
                    help.contains(&row),
                    "la barra de `{}` anuncia `{}` y la ayuda no la documenta: si el \
                     estado se come esa tecla, el usuario no tiene donde encontrarla",
                    name,
                    key
                );
                checked += 1;
            }
            assert!(
                checked >= 6,
                "la barra de `{}` solo declaro {} teclas de una letra: si el parseo \
                 se rompe, este test pasa sin medir nada",
                name,
                checked
            );
        }
        // SONDA DE CONTROL: una tecla que la ayuda NO documenta tiene que fallar la
        // comprobacion. `z` no esta atada en ningun sitio.
        for (name, help) in [("TMUX_HELP", TMUX_HELP), ("JIRA_HELP", JIRA_HELP)] {
            assert!(
                !help.contains("\n   z "),
                "sonda: `{}` no puede documentar `z`, o la comprobacion de arriba no \
                 podria fallar nunca",
                name
            );
        }
    }

    /// LAS TECLAS QUE LA BARRA DESCARTA, DERIVADAS DE LA PANTALLA DIBUJADA.
    ///
    /// Un item se da por descartado si NO aparece ENTERO en la barra —el mismo
    /// criterio que `keys_drawn_whole`, y por el mismo motivo: `[p]repare` cortado
    /// a `[p]r` no le dice al usuario nada de lo que hace `p`, asi que cuenta como
    /// descartado. De cada item descartado salen TODAS sus teclas, porque un solo
    /// item puede nombrar varias (`[n]ew [e]dit [d]el`) y perderlo las pierde las
    /// tres a la vez.
    ///
    /// NO se supone la lista: se deriva de la LINEA COMPUESTA, igual que hace
    /// `the_status_bar_never_draws_fewer_keys_than_it_does_today`. Escribirla a
    /// mano seria un literal que envejece con el primer cambio de presupuesto, y
    /// entonces el test mediria una poblacion que ya no es la que se descarta.
    fn keys_dropped_by(keys: &str, bar: &str) -> Vec<char> {
        keys.split("  ")
            .filter(|item| !item.is_empty())
            .filter(|item| !bar.contains(*item))
            .flat_map(keys_named_by)
            .collect()
    }

    #[test]
    fn every_key_the_bar_drops_at_80_columns_is_in_the_help() {
        // LA CONDICION QUE T14b PUSO A «DESCARTAR POR EL FINAL».
        //
        // La barra RECUERDA y la ayuda REFERENCIA: descartar por el final solo es
        // aceptable si lo descartado se puede ENCONTRAR. *Un texto que no se
        // renderiza no existe*, asi que una tecla que la barra no pinta y la ayuda
        // no documenta no existe para el usuario EN NINGUN SITIO.
        //
        // POR QUE NO BASTA `every_key_the_bars_drop_is_in_the_help`, que esta
        // justo encima: aquel recorre TODAS las teclas de la constante y solo coge
        // las de UNA letra (`announced_keys`). Con eso, las que se descartan de
        // verdad —MEDIDAS aqui: `[1-9] lane` y `[J/K] swimlane` en tmux— quedan
        // FUERA de su poblacion, que es justo al reves de lo que hace falta. Este
        // test invierte la pregunta: primero se mide QUE se cae, y despues se
        // exige que eso este documentado.
        //
        // MEDIDO en este ciclo, a 80x24 y con el estado mas corto que existe
        // (`ready`, que deja 69 columnas a las teclas):
        //
        // ```text
        // jira: [p]repare (cortada a `[p]r`), [v]erify, [w]orktree
        // tmux: [n]ew [e]dit [d]el, [y] copy, [1-9] lane, [J/K] swimlane,
        //       [R] rename, [r]efresh
        // ```
        //
        // Que `[v]erify` y `[w]orktree` se caigan es CORRECTO y esta decidido: `w`
        // es la unica destructiva y la menos frecuente, `v` se usa una vez por
        // story. Lo que este test ata no es que quepan —no caben— sino que quien
        // las busque las encuentre en la ayuda, que tiene scroll desde T14b.
        //
        // LAS DOS BARRAS, porque *la clase, no la instancia*: este defecto llego
        // hasta aqui por arreglar una barra y no mirar la hermana.
        for (name, keys, help, mut app) in [
            (
                "jira",
                JIRA_BOARD_KEYS,
                JIRA_HELP,
                board_with_assigned_pane("%260", false),
            ),
            ("tmux", TMUX_BOARD_KEYS, TMUX_HELP, tmux_board()),
        ] {
            // El estado MAS CORTO es el que deja MAS sitio a las teclas: lo que se
            // cae con el se cae con cualquiera. Medir con uno largo inflaria la
            // poblacion y taparia el caso que importa.
            app.status = SHORTEST_STATUS.to_string();
            let bar = drawn_status_bar(&app);
            let dropped = keys_dropped_by(keys, &bar);

            for key in &dropped {
                assert!(
                    help_documents(help, *key),
                    "la barra de `{}` DESCARTA `{}` a 80 columnas y la ayuda no la \
                     documenta: el usuario no la ve en la barra ni la encuentra \
                     donde tiene que ir a buscarla.\nbarra: [{}]",
                    name,
                    key,
                    bar
                );
            }

            // Y QUE LA POBLACION NO ESTE VACIA. Sin esta cota, un `keys_dropped_by`
            // roto —o una barra que un dia lo dibujara todo— dejaria el bucle sin
            // una sola vuelta y el test pasaria sin medir nada, que es la forma mas
            // silenciosa de perder una red.
            assert!(
                !dropped.is_empty(),
                "la barra de `{}` no descarta ninguna tecla a 80 columnas: si eso es \
                 cierto, este test ya no mide nada y hay que replantearlo.\nbarra: [{}]",
                name,
                bar
            );
        }
    }

    #[test]
    fn the_help_lookup_of_the_dropped_keys_can_fail() {
        // SONDA DE CONTROL del test de arriba: *demuestra que tu sonda PUEDE
        // fallar*. Sin esto, «ninguna descartada falta en la ayuda» podria
        // significar solo que `help_documents` dice que si a todo.
        //
        // Se comprueba sobre las DOS ayudas y con una tecla que ninguna documenta.
        for (name, help) in [("TMUX_HELP", TMUX_HELP), ("JIRA_HELP", JIRA_HELP)] {
            assert!(
                !help_documents(help, 'z'),
                "`{}` no puede documentar `z`, o la comprobacion de las descartadas \
                 no podria fallar nunca",
                name
            );
            // Y el SI, sobre una tecla que las dos ayudas SI documentan: una sonda
            // que solo mide el no podria estar diciendo que no a todo.
            assert!(
                help_documents(help, 's'),
                "`{}` documenta `s` y la sonda dice que no: entonces diria que no a \
                 todo y el test de arriba pasaria por el motivo equivocado",
                name
            );
        }
    }

    /// Si la ayuda DOCUMENTA una tecla, en cualquiera de las formas en que la
    /// escribe: la fila `   <tecla>   <que hace>` de la mayoria, `   1 … 9   ` del
    /// rango de lanes y `   shift+J   ` de las de swimlane.
    ///
    /// Se ancla al comienzo de linea y no se hace un `contains` suelto: la letra
    /// `s` aparece en cualquier palabra inglesa, y con un `contains` toda tecla
    /// pareceria documentada — la sonda de control no podria fallar jamas.
    fn help_documents(help: &str, key: char) -> bool {
        help.contains(&format!("\n   {} ", key))
            || help.contains(&format!("\n   shift+{} ", key))
            // `[1-9] lane` se documenta como un RANGO, que es como el usuario lo
            // lee; exigir una fila por digito seria pedirle a la ayuda una forma
            // que nunca ha tenido.
            || (key.is_ascii_digit() && help.contains("\n   1 … 9 "))
    }

    /// Las teclas que `main.rs` ata en un brazo, LEIDAS DEL FUENTE. Es la fuente
    /// INDEPENDIENTE de la poblacion: lo que el binario hace de verdad, y no lo
    /// que la barra dice que hace.
    ///
    /// Fuera los ALIAS DE NAVEGACION (`h/j/k/l`): la barra los anuncia como
    /// `[←→↑↓] nav` y no como letras sueltas, asi que exigirlos con su propio
    /// `[x]` seria pedirle a la barra algo que nunca ha dicho.
    fn keys_bound_in(func: &str) -> Vec<char> {
        let arm = key_arm(func);
        let mut found: Vec<char> = arm
            .split("KeyCode::Char('")
            .skip(1)
            .filter_map(|s| s.chars().next())
            .filter(|c| !matches!(c, 'h' | 'j' | 'k' | 'l'))
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Todas las teclas que un texto de barra NOMBRA, en cualquiera de sus formas:
    /// `[s]tart`, `[J/K] swimlane` y `[1-9] lane`. `announced_keys` solo coge los
    /// `[x]` de UNA letra —es lo que necesita quien busca teclas de `Char` sueltas—
    /// y con eso una barra que anunciara `J` solo dentro de `[J/K]` pareceria no
    /// nombrarla. Aqui la pregunta es otra: *¿puede el usuario DESCUBRIRLA?*, y
    /// para eso `[J/K]` cuenta.
    fn keys_named_by(text: &str) -> Vec<char> {
        text.split('[')
            .skip(1)
            .filter_map(|s| s.split_once(']'))
            .flat_map(|(k, _)| k.chars().collect::<Vec<_>>())
            .filter(|c| c.is_ascii_alphanumeric() || *c == '?')
            .collect()
    }

    #[test]
    fn the_bars_name_every_key_that_main_binds() {
        // EL HUECO QUE CIERRA, y por que el test de al lado no lo tapaba.
        //
        // `every_key_the_bars_drop_is_in_the_help` DERIVA SU POBLACION DE LA PROPIA
        // CONSTANTE que quiere proteger, asi que una tecla RETIRADA de la constante
        // sale tambien de la poblacion y no queda nada que comprobar: la cota
        // `checked >= 6` la absorbe. MEDIDO en este ciclo — borrar `[v]erify` de
        // `JIRA_BOARD_KEYS` dejaba los 682 tests VERDES, y borrar `[p]repare`
        // tambien. *Una sonda que deriva su poblacion de lo que quiere proteger no
        // protege nada.*
        //
        // Aqui la poblacion sale de `main.rs`, que es INDEPENDIENTE de la barra: si
        // el binario ata una tecla, la barra tiene que nombrarla. Retirar una tecla
        // de la constante sin desatarla del binario TUMBA este test.
        //
        // Es el reverso exacto de `every_key_the_jira_board_names_really_exists`
        // —que va de la barra al codigo— y hacen falta LOS DOS: aquel caza teclas
        // INVENTADAS, este caza teclas PERDIDAS.
        //
        // LAS DOS BARRAS, porque *cerrar un defecto en una poblacion obliga a mirar
        // las hermanas*: este defecto es T14b reintroducido, y llego hasta aqui
        // justamente por arreglar una barra y no la otra.
        for (name, func, keys) in [
            ("jira", "fn on_jira_board_key", JIRA_BOARD_KEYS),
            ("tmux", "fn on_tmux_board_key", TMUX_BOARD_KEYS),
        ] {
            let bound = keys_bound_in(func);
            assert!(
                bound.len() >= 6,
                "`{}` solo declaro {} teclas: si el parseo de `main.rs` se rompe, \
                 este test pasa sin medir nada",
                func,
                bound.len()
            );
            let named = keys_named_by(keys);
            for c in &bound {
                assert!(
                    named.contains(c),
                    "`main.rs` ata `{}` en `{}` y la barra de `{}` NO la nombra: una \
                     tecla que el usuario no puede descubrir no existe para el.\n[{}]",
                    c,
                    func,
                    name,
                    keys
                );
            }
        }
    }

    #[test]
    fn the_population_of_the_bars_is_read_from_an_independent_source() {
        // SONDA DE CONTROL del test de arriba: hay que demostrar que PUEDE fallar,
        // porque su valor entero esta en cazar la tecla que se cae de la constante.
        //
        // Se retira una tecla de una COPIA de la constante y se comprueba que la
        // poblacion leida de `main.rs` la echa de menos. Sin esto, un
        // `keys_bound_in` que devolviera la lista vacia dejaria el test de arriba
        // pasando sin mirar nada — que es exactamente el fallo que este ciclo
        // cierra, repetido un nivel mas abajo.
        for (name, func, keys, dropped) in [
            ("jira", "fn on_jira_board_key", JIRA_BOARD_KEYS, 'v'),
            ("tmux", "fn on_tmux_board_key", TMUX_BOARD_KEYS, 'y'),
        ] {
            let bound = keys_bound_in(func);
            assert!(
                bound.contains(&dropped),
                "`main.rs` tiene que atar `{}` en `{}`, o esta sonda no mide nada",
                dropped,
                func
            );
            // La constante SIN esa tecla: lo que quedaria si alguien la borrase.
            let mutated: String = keys
                .split("  ")
                .filter(|part| !part.starts_with(&format!("[{}]", dropped)))
                .collect::<Vec<_>>()
                .join("  ");
            let named = keys_named_by(&mutated);
            assert!(
                !named.contains(&dropped),
                "la mutacion de `{}` no llego a quitar `{}`: la sonda estaria \
                 midiendo la constante intacta.\n[{}]",
                name,
                dropped,
                mutated
            );
            assert!(
                bound.iter().any(|c| !named.contains(c)),
                "con `{}` fuera de la barra de `{}`, la poblacion de `main.rs` \
                 tendria que echar en falta algo — y no lo echa: la fuente no es \
                 independiente.\n[{}]",
                dropped,
                name,
                mutated
            );
        }
    }

    // ---- T15: el cuadro de la preparacion del despliegue --------------------

    /// La ruta REAL del prompt en la maquina del usuario, con SU clave larga.
    ///
    /// Medir con `deploy-RM-9.md` mediria el caso mas corto, que no es el que el
    /// usuario tiene: sus proyectos son `PROJECT-1234` y su estado cuelga de
    /// `~/.local/state`.
    const REAL_PROMPT_PATH: &str = "/home/ubuntu/.local/state/ckan/deploy-PROJECT-1234.md";

    fn prepare_mode(pr_url: Option<&str>) -> Prepare {
        Prepare {
            story_key: "PROJECT-1234".into(),
            summary: "Arreglar el reproductor de audio en Safari".into(),
            repo: std::path::PathBuf::from("/home/ubuntu/me/revolucionmusic.com"),
            branch: "feat/project-1234".into(),
            pr_url: pr_url.map(|s| s.to_string()),
            prompt_path: std::path::PathBuf::from(REAL_PROMPT_PATH),
        }
    }

    #[test]
    fn the_prepare_confirmation_shows_the_prompt_path_at_80x24() {
        // EL DATO QUE EL USUARIO PIDIO LEER, MEDIDO EN LA PANTALLA DIBUJADA: un
        // texto que no se renderiza no existe, y el modelo puede llevar la ruta
        // correcta con la pantalla sin ensenarla.
        //
        // A 80x24, que es el minimo declarado y donde ckan vive de verdad.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(Some(
            "https://github.com/me/revolucionmusic.com/pull/128",
        )));
        let screen = render_board(&a, 80, 24);

        // LA COLA DE LA RUTA, que es lo que distingue el prompt de una story del de
        // otra (`…deploy-PROJECT-1234.md` contra `…deploy-PROJECT-12340.md`).
        // `clip_middle` la conserva a proposito; un recorte por el final dibujaria
        // dos rutas identicas.
        assert!(
            screen.contains("deploy-PROJECT-1234.md"),
            "la cola de la ruta tiene que verse a 80x24:\n{}",
            screen
        );
        // Y EL PRINCIPIO TAMBIEN, para que el usuario sepa que NO esta en su
        // worktree —que es lo que `w` destruye—.
        assert!(
            screen.contains("/home/ubuntu"),
            "y el principio de la ruta, para saber DONDE queda:\n{}",
            screen
        );
        // LA FRASE QUE DICE QUE CKAN NO DESPLIEGA, dibujada. Es lo que el usuario
        // pidio poder leer antes de aceptar. Sale de la CONSTANTE y no de un literal
        // copiado: reescribirla aqui dejaria este test verde buscando una frase que
        // el cuadro ya no pinta. Lo que ATA su contenido es
        // `the_prepare_box_says_ckan_will_not_deploy_before_accepting`.
        assert!(
            screen.contains(PREPARE_CLOSING),
            "el cuadro tiene que decir que ckan no despliega:\n{}",
            screen
        );
        // Y NINGUNA PALABRA QUE AFIRME UN DESPLIEGUE.
        assert!(
            !screen.contains("Deploying") && !screen.contains("Deployed"),
            "el cuadro no puede afirmar un despliegue:\n{}",
            screen
        );

        // LA TECLA QUE EL CUADRO ANUNCIA ES LA QUE `main.rs` ACEPTA, extraida del
        // dibujado y comparada con la FUENTE: lo que el usuario LEE contra lo que
        // el binario HACE. Mismo par de fuentes independientes que en el cuadro de
        // la limpieza.
        let box_row = screen
            .lines()
            .find(|l| l.contains('\u{255a}'))
            .expect("el pie del cuadro tiene que estar dibujado");
        let announced = box_row
            .split_once('[')
            .and_then(|(_, r)| r.split_once(']'))
            .map(|(k, _)| k.to_string())
            .unwrap_or_else(|| panic!("el cuadro no anuncia ninguna tecla:\n[{}]", box_row));
        assert_eq!(announced.chars().count(), 1, "[{}]", box_row);
        let arm = include_str!("main.rs")
            .split("Mode::PrepareConfirm(p) => match k.code {")
            .nth(1)
            .and_then(|s| s.split("_ =>").next())
            .expect("el brazo `PrepareConfirm` tiene que existir en main.rs");
        assert!(
            arm.contains(&format!("KeyCode::Char('{}')", announced)),
            "el CUADRO anuncia `{}` y `main.rs` NO la acepta:\ncuadro: [{}]\nmain.rs:{}",
            announced,
            box_row,
            arm
        );
        // SONDA DE CONTROL: una tecla que el brazo NO ata tiene que fallarlo.
        assert!(
            !arm.contains("KeyCode::Char('z')"),
            "esta sonda demuestra que la comprobacion de arriba puede fallar:\n{}",
            arm
        );
        // Y NO SE ACEPTA CON LA TECLA QUE LO ABRE: con `p` aqui, `pp` de una
        // tecleada prepararia sin pintar un solo frame.
        assert!(
            !arm.contains("KeyCode::Char('p')"),
            "`p` ABRE el cuadro; aceptarlo con ella no confirma nada:\n{}",
            arm
        );
    }

    #[test]
    fn the_prepare_confirmation_says_when_the_url_is_not_recorded() {
        // LA FILA DE LA URL NO DESAPARECE cuando no consta: un cuadro al que le
        // falta una fila se lee como completo, y el usuario no sabria que el prompt
        // sale sin ese dato. Se mide EN LA PANTALLA.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(None));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("pull request"),
            "la fila del Pull Request sigue estando:\n{}",
            screen
        );
        assert!(
            screen.contains("not recorded"),
            "y DICE que la url no consta:\n{}",
            screen
        );
        // Y NO SE INVENTA NINGUNA.
        assert!(
            !screen.contains("http"),
            "no puede aparecer ninguna url inventada:\n{}",
            screen
        );

        // SONDA DE CONTROL: con la url puesta SI se dibuja, y ya no dice que falta.
        // Sin ella, un cuadro que nunca pintara la url pasaria lo de arriba.
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(Some(
            "https://github.com/me/revolucionmusic.com/pull/128",
        )));
        let with = render_board(&a, 80, 24);
        assert!(
            with.contains("pull/128"),
            "sonda: con url puesta, el cuadro la ensena:\n{}",
            with
        );
        assert!(
            !with.contains("not recorded"),
            "y no puede decir ademas que no consta:\n{}",
            with
        );
    }

    #[test]
    fn the_number_of_the_pull_request_survives_the_clip_at_80x24() {
        // EL DEFECTO QUE ESTE TEST CIERRA, medido dibujando: la fila de la url se
        // recortaba por el FINAL como las demas filas etiquetadas, y con una url
        // real del usuario el corte caia justo en `…/pull` — el NUMERO desaparecia.
        //
        // Y ese numero es lo unico que distingue un Pull Request de otro. Con dos
        // urls del mismo repo, el cuadro dibujaba EXACTAMENTE lo mismo para las dos,
        // que es justo lo que el usuario lee para saber QUE se va a desplegar.
        let mut a = board_with_assigned_pane("%260", true);
        let long = "https://github.com/revoluciontech/revolucionmusic.com/pull/128";
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(Some(long)));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("pull/128"),
            "el numero del Pull Request tiene que verse a 80x24:\n{}",
            screen
        );

        // SONDA DE CONTROL: DOS urls que solo se diferencian AL FINAL tienen que
        // dibujarse DISTINTAS. Sin esto, un recorte que conservara solo la cabeza
        // pasaria la comprobacion de arriba si la cabeza casualmente la contuviera.
        let other = "https://github.com/revoluciontech/revolucionmusic.com/pull/1280";
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(Some(other)));
        let second = render_board(&a, 80, 24);
        assert!(
            second.contains("pull/1280"),
            "y la otra tambien:\n{}",
            second
        );
        assert_ne!(
            screen, second,
            "dos Pull Requests distintos no pueden dibujarse igual: es el dato que \
             decide si el usuario acepta"
        );
    }

    #[test]
    fn the_prepare_bar_announces_the_key_the_box_announces() {
        // DOS TEXTOS DEL MISMO BINARIO NO PUEDEN CONTRADECIRSE SOBRE EL MISMO
        // FLUJO: el pie del cuadro y la barra salen de LA MISMA constante, y esto
        // lo ata leyendo la PANTALLA. Con dos literales iguales escritos aparte,
        // cambiar la tecla en un sitio dejaba al otro anunciando la vieja.
        let mut a = board_with_assigned_pane("%260", true);
        a.status = "ready".into();
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(Some("https://x/pull/1")));
        let bar = drawn_status_bar(&a);
        assert!(
            bar.contains("[y] prepare"),
            "la barra tiene que anunciar la misma tecla que el cuadro:\n[{}]",
            bar
        );
        // Y NO el `[esc] cancel` generico, que escondia la unica tecla que importa.
        assert!(
            !bar.contains("[esc] cancel"),
            "la confirmacion tiene su propia linea:\n[{}]",
            bar
        );
        // Y LA LINEA COMPUESTA CABE. Es la sonda de que se lee la PANTALLA.
        assert!(
            columns(bar.trim_end()) <= DRAWN_STATUS_COLS,
            "la barra mide {} columnas para las {} que hay:\n[{}]",
            columns(bar.trim_end()),
            DRAWN_STATUS_COLS,
            bar
        );
    }

    #[test]
    fn no_row_of_the_prepare_box_is_lost_at_80x24() {
        // UN DESCARTE SILENCIOSO TAMBIEN CUENTA EN EL DIBUJADO: el `Paragraph` del
        // cuadro no hace scroll, asi que lo que no cabe desaparece SIN MARCA. Aqui
        // se mide con los datos MAS LARGOS que el cuadro puede recibir —clave larga,
        // summary largo, url larga, rutas reales— que es el caso que empuja filas
        // fuera.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::PrepareConfirm(Prepare {
            story_key: "PROJECT-1234".into(),
            summary: "Arreglar el reproductor de audio en Safari y en el iPad viejo".into(),
            repo: std::path::PathBuf::from("/home/ubuntu/work/proyectos/revolucionmusic.com"),
            branch: "feat/project-1234-reproductor-de-audio".into(),
            pr_url: Some(
                "https://github.com/revoluciontech/revolucionmusic.com/pull/12345".into(),
            ),
            prompt_path: std::path::PathBuf::from(REAL_PROMPT_PATH),
        });
        let screen = render_board(&a, 80, 24);
        // LAS CUATRO ETIQUETAS Y LAS DOS FRASES, todas dibujadas. Si alguna se
        // cayera por abajo, el aviso que dice que no se despliega nada seria justo
        // lo que se pierde.
        for needle in [
            "story",
            "branch",
            "pull request",
            "repo",
            "writes the prompt to",
            // La frase de cierre ENTERA y no un trozo: es la que dice que ckan no
            // despliega y de quien es el disparo, o sea justo lo que se perderia si
            // el cuadro empujara una fila fuera.
            PREPARE_CLOSING,
        ] {
            assert!(
                screen.contains(needle),
                "la fila «{}» no se dibuja a 80x24 con los datos largos:\n{}",
                needle,
                screen
            );
        }
        // Y NINGUNA fila del cuadro se pasa del interior: lo que no cabe a lo ancho
        // tambien desaparece sin marca.
        let widths: Vec<usize> = screen
            .lines()
            .filter(|l| l.contains('\u{2551}'))
            .map(|l| {
                l.chars()
                    .skip_while(|c| *c != '\u{2551}')
                    .skip(1)
                    .take_while(|c| *c != '\u{2551}')
                    .count()
            })
            .collect();
        assert!(
            !widths.is_empty(),
            "el cuadro tiene que estar dibujado:\n{}",
            screen
        );
        // Todas las filas del cuadro miden lo mismo: el interior. Si alguna midiera
        // mas, se habria salido del marco.
        let inner = widths.iter().copied().max().unwrap_or(0);
        assert!(
            widths.iter().all(|w| *w == inner),
            "las filas del cuadro no miden todas el interior ({:?}):\n{}",
            widths,
            screen
        );
    }

    #[test]
    fn the_prepare_box_says_ckan_will_not_deploy_before_accepting() {
        // DONDE EL USUARIO DECIDE ES DONDE TIENE QUE LEERLO. El cuadro se dibuja
        // ANTES de aceptar, asi que esta es la ultima pantalla en la que puede
        // enterarse de dos cosas que hasta esta ronda no le decia NADIE:
        //
        //   1. que ckan NO va a desplegar —la frase que lo explicaba vivia dentro
        //      del fichero del prompt, que lee la maquina y no el—, y
        //   2. que el disparo es SUYO.
        //
        // Se lee de la PANTALLA DIBUJADA a 80x24 y no de la constante: el cuadro
        // recorta cada fila al interior y no hace scroll, o sea que una frase
        // correcta que no quepa desaparece SIN MARCA.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::PrepareConfirm(prepare_mode(Some(
            "https://github.com/revoluciontech/revolucionmusic.com/pull/128",
        )));
        let screen = render_board(&a, 80, 24);

        // 1. QUE CKAN NO DESPLIEGA, con el nombre del producto dentro: "nothing is
        // deployed" a secas describe el instante y no promete nada del siguiente.
        assert!(
            screen.contains("ckan does NOT deploy"),
            "el cuadro tiene que decir que ckan NO despliega, a 80x24:\n{}",
            screen
        );
        // 2. Y DE QUIEN ES EL DISPARO.
        assert!(
            screen.contains("You fire the deploy"),
            "y de quien es el disparo:\n{}",
            screen
        );
        // Y LA FRASE ENTERA, sin recortar: `clip_value` corta por el final, asi que
        // media frase seguiria conteniendo la primera mitad y pasaria lo de arriba
        // mientras el usuario pierde la instruccion. Es *un recorte que deja la frase
        // incompleta es peor que no decirla*.
        assert!(
            screen.contains(PREPARE_CLOSING),
            "la frase de cierre no se dibuja ENTERA ({} columnas) a 80x24:\n{}",
            columns(PREPARE_CLOSING),
            screen
        );

        // SONDA DE CONTROL: la comprobacion de arriba PUEDE fallar. Una frase mas
        // larga que el interior se recorta y deja de encontrarse — que es el modo de
        // fallo que este test vigila, no una hipotesis.
        let inner = screen
            .lines()
            .filter(|l| l.contains('\u{2551}'))
            .map(|l| {
                columns(
                    &l.chars()
                        .skip_while(|c| *c != '\u{2551}')
                        .skip(1)
                        .take_while(|c| *c != '\u{2551}')
                        .collect::<String>(),
                )
            })
            .max()
            .unwrap_or(0);
        assert!(
            inner > 0,
            "sonda: el cuadro tiene que estar dibujado para medir su interior:\n{}",
            screen
        );
        assert!(
            columns(PREPARE_CLOSING) <= inner,
            "sonda: la frase mide {} columnas y el interior son {}",
            columns(PREPARE_CLOSING),
            inner
        );
        // Y el recorte que la dibujaria PIERDE el final de una frase que no cabe. Es
        // el mismo `clip_value` que usa el cuadro, con el mismo presupuesto:
        // demuestra que la busqueda literal de arriba caza el caso malo en vez de
        // pasar sola. El sufijo se dimensiona contra el interior MEDIDO, no contra
        // un numero cableado que se quedaria obsoleto si el cuadro cambiara de ancho.
        let ending = " · and the rest of the sentence, which does not fit";
        let too_long = format!("{}{}", PREPARE_CLOSING, ending);
        assert!(
            columns(&too_long) > inner,
            "sonda: la frase de control ({} columnas) tiene que pasarse del interior \
             ({})",
            columns(&too_long),
            inner
        );
        assert!(
            !clip_value(&too_long, inner).contains("does not fit"),
            "sonda: `clip_value` tiene que PERDER el final de una frase que no cabe, \
             o encontrar la de verdad en la pantalla no probaria nada: [{}]",
            clip_value(&too_long, inner)
        );
    }

    // ---- T16: el cuadro de la comprobacion de produccion --------------------

    /// La ruta REAL del prompt de comprobacion, con la clave LARGA del usuario.
    ///
    /// Medir con `prodcheck-RM-9.md` mediria el caso mas corto, que no es el que el
    /// usuario tiene.
    const REAL_CHECK_PATH: &str = "/home/ubuntu/.local/state/ckan/prodcheck-PROJECT-1234.md";

    fn prod_check_mode(prod_url: Option<&str>) -> ProdCheck {
        ProdCheck {
            story_key: "PROJECT-1234".into(),
            summary: "Arreglar el reproductor de audio en Safari".into(),
            repo: std::path::PathBuf::from("/home/ubuntu/me/revolucionmusic.com"),
            branch: "feat/project-1234".into(),
            prod_url: prod_url.map(|s| s.to_string()),
            prompt_path: std::path::PathBuf::from(REAL_CHECK_PATH),
        }
    }

    #[test]
    fn the_prod_check_confirmation_shows_the_url_and_the_prompt_path_at_80x24() {
        // LOS DOS DATOS QUE EL USUARIO TIENE QUE LEER ANTES DE ACEPTAR, medidos EN
        // LA PANTALLA DIBUJADA: *un texto que no se renderiza no existe*, y el
        // modelo puede llevarlos con la pantalla sin ensenarlos.
        //
        // A 80x24, que es el minimo declarado y donde ckan vive de verdad.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::ProdCheckConfirm(prod_check_mode(Some(
            "https://revolucionmusic.com",
        )));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains("https://revolucionmusic.com"),
            "la url de produccion tiene que verse a 80x24:\n{}",
            screen
        );
        // La COLA de la ruta, que es lo que distingue un prompt de otro: `clip_middle`
        // la conserva a proposito.
        assert!(
            screen.contains("prodcheck-PROJECT-1234.md"),
            "la ruta del prompt tiene que verse, y con su cola:\n{}",
            screen
        );
        // Y LA RAMA Y EL REPO, que son los otros dos datos del prompt.
        assert!(
            screen.contains("feat/project-1234"),
            "la rama desplegada tiene que verse:\n{}",
            screen
        );
        assert!(
            screen.contains("revolucionmusic.com"),
            "y el repo:\n{}",
            screen
        );
    }

    #[test]
    fn the_prod_check_box_says_ckan_never_touches_production() {
        // DONDE EL USUARIO DECIDE ES DONDE TIENE QUE LEERLO. Esta es la ultima
        // pantalla antes de aceptar, y lo que dice es la propiedad que define la
        // tecla: ckan no toca produccion, y lo que va a mirar es el pane.
        //
        // Se lee de la PANTALLA DIBUJADA a 80x24 y no de la constante: el cuadro
        // recorta cada fila al interior y no hace scroll, o sea que una frase
        // correcta que no quepa desaparece SIN MARCA.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::ProdCheckConfirm(prod_check_mode(Some(
            "https://revolucionmusic.com/es/artistas",
        )));
        let screen = render_board(&a, 80, 24);

        assert!(
            screen.contains("ckan never touches production"),
            "el cuadro tiene que decir que ckan NO toca produccion, a 80x24:\n{}",
            screen
        );
        assert!(
            screen.contains("That pane only reads"),
            "y que lo que mira es el pane, en solo lectura:\n{}",
            screen
        );
        // Y LA FRASE ENTERA, sin recortar: `clip_value` corta por el final, asi que
        // media frase seguiria conteniendo la primera mitad y pasaria lo de arriba
        // mientras el usuario pierde la mitad que importa.
        assert!(
            screen.contains(PROD_CHECK_CLOSING),
            "la frase de cierre no se dibuja ENTERA ({} columnas) a 80x24:\n{}",
            columns(PROD_CHECK_CLOSING),
            screen
        );
        // Y EL TITULO DICE READ ONLY: es lo primero que se lee.
        assert!(
            screen.contains("read only"),
            "el titulo tiene que decir que es solo lectura:\n{}",
            screen
        );

        // SONDA DE CONTROL: la comprobacion de arriba PUEDE fallar. Una frase mas
        // larga que el interior se recorta y deja de encontrarse — que es el modo de
        // fallo que este test vigila, no una hipotesis.
        let inner = screen
            .lines()
            .filter(|l| l.contains('\u{2551}'))
            .map(|l| {
                columns(
                    &l.chars()
                        .skip_while(|c| *c != '\u{2551}')
                        .skip(1)
                        .take_while(|c| *c != '\u{2551}')
                        .collect::<String>(),
                )
            })
            .max()
            .unwrap_or(0);
        assert!(
            inner > 0,
            "sonda: el cuadro tiene que estar dibujado para medir su interior:\n{}",
            screen
        );
        assert!(
            columns(PROD_CHECK_CLOSING) <= inner,
            "sonda: la frase mide {} columnas y el interior son {}",
            columns(PROD_CHECK_CLOSING),
            inner
        );
        let too_long = format!(
            "{}{}",
            PROD_CHECK_CLOSING, " · and the rest of the sentence, which does not fit"
        );
        assert!(
            columns(&too_long) > inner,
            "sonda: la frase de control ({} columnas) tiene que pasarse del interior ({})",
            columns(&too_long),
            inner
        );
        assert!(
            !clip_value(&too_long, inner).contains("does not fit"),
            "sonda: `clip_value` tiene que PERDER el final de una frase que no cabe, \
             o encontrar la de verdad en la pantalla no probaria nada: [{}]",
            clip_value(&too_long, inner)
        );
    }

    #[test]
    fn a_prod_check_box_without_the_url_says_so_and_names_the_fix() {
        // LO QUE FALTA SE DICE, y aqui ademas se dice DONDE SE ARREGLA: el usuario
        // esta a un `y` de abrir una sesion que no va a saber donde mirar, y esta es
        // la pantalla donde puede evitarlo.
        //
        // Medido a 80x24 y ENTERO: una explicacion cortada a media palabra se lee
        // peor que ninguna.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::ProdCheckConfirm(prod_check_mode(None));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains(PROD_CHECK_NO_URL),
            "la frase de «no consta» ({} columnas) tiene que dibujarse ENTERA a \
             80x24:\n{}",
            columns(PROD_CHECK_NO_URL),
            screen
        );
        // LA FILA SIGUE ESTANDO: un cuadro al que le desaparece una fila parece
        // completo, y el usuario aceptaria sin enterarse.
        assert!(
            screen.contains("production"),
            "la fila de produccion no puede desaparecer:\n{}",
            screen
        );
        // Y NO SE INVENTA NINGUNA URL.
        assert!(
            !screen.contains("http"),
            "sin url no puede aparecer ninguna inventada:\n{}",
            screen
        );

        // SONDA DE CONTROL: CON la url, el cuadro SI dibuja una y NO dice que falte.
        // Sin ella, un cuadro que nunca pintara la url pasaria lo de arriba.
        let mut b = board_with_assigned_pane("%261", true);
        b.mode = crate::app::Mode::ProdCheckConfirm(prod_check_mode(Some(
            "https://revolucionmusic.com",
        )));
        let with = render_board(&b, 80, 24);
        assert!(with.contains("https://revolucionmusic.com"), "{}", with);
        assert!(
            !with.contains(PROD_CHECK_NO_URL),
            "con url no se puede decir ademas que no consta:\n{}",
            with
        );
    }

    #[test]
    fn the_prod_check_box_fits_its_rows_at_80x24_with_the_longest_data() {
        // EL CUADRO NO HACE SCROLL: lo que no cabe DESAPARECE, y lo primero que se
        // cae es lo ultimo, o sea la frase que dice que ckan no toca produccion.
        //
        // Se mide con los datos MAS LARGOS que el cuadro puede recibir —clave larga,
        // summary largo, url larga, rutas reales— que es el caso que empuja filas
        // fuera.
        let mut a = board_with_assigned_pane("%260", true);
        let mut c = prod_check_mode(Some(
            "https://revolucionmusic.com/es/artistas/un-nombre-bastante-largo/discografia",
        ));
        c.summary = "Arreglar el reproductor de audio en Safari y en los navegadores \
                     basados en WebKit de iOS"
            .into();
        a.mode = crate::app::Mode::ProdCheckConfirm(c);
        let screen = render_board(&a, 80, 24);
        // NINGUNA fila se cae: si alguna lo hiciera, el cuadro lo DIRIA con la linea
        // de sobrante, y encontrarla es el fallo.
        assert!(
            !screen.contains("more rows cut off") && !screen.contains("more row cut off"),
            "con los datos mas largos el cuadro pierde filas a 80x24:\n{}",
            screen
        );
        // Y LA FRASE DE CIERRE —la ultima, o sea la primera en caerse— sigue ahi.
        assert!(
            screen.contains(PROD_CHECK_CLOSING),
            "la frase de cierre es la primera que se cae, y tiene que seguir:\n{}",
            screen
        );
    }

    #[test]
    fn the_prod_check_bar_announces_the_key_that_accepts_it() {
        // LA BARRA Y EL CUADRO NO PUEDEN CONTRADECIRSE sobre el mismo momento: los
        // dos pintan LA MISMA constante, y esto lo mide en la pantalla.
        //
        // Y LA TECLA QUE SE ANUNCIA TIENE QUE EXISTIR: se lee `main.rs` en vez de
        // fiarse de que el brazo este.
        let mut a = board_with_assigned_pane("%260", true);
        a.mode = crate::app::Mode::ProdCheckConfirm(prod_check_mode(Some(
            "https://revolucionmusic.com",
        )));
        let screen = render_board(&a, 80, 24);
        assert!(
            screen.contains(PROD_CHECK_CONFIRM_KEYS),
            "la barra tiene que anunciar las teclas del cuadro:\n{}",
            screen
        );
        let main_rs = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .expect("main.rs se lee");
        let arm = main_rs
            .split("Mode::ProdCheckConfirm(c) => match k.code {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("el brazo `ProdCheckConfirm` tiene que existir en main.rs");
        assert!(
            arm.contains("KeyCode::Char('y')"),
            "el cuadro anuncia `y`, asi que `y` tiene que aceptar en main.rs: {}",
            arm
        );
        // Y NO LA `v` QUE LO ABRIO: repetir la tecla que acabas de pulsar es lo que
        // hace el autorepeat solo.
        assert!(
            !arm.contains("KeyCode::Char('v')"),
            "el cuadro NO se puede aceptar con la tecla que lo abrio: {}",
            arm
        );
    }

}

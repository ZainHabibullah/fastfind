//! The window's text in every supported language (SPEC.md §20).
//!
//! One row per text, one column per [`Lang`] in `Lang::ALL` order: English,
//! Spanish, French, German, Portuguese (Brazil), Chinese (Simplified),
//! Chinese (Traditional), Japanese, Finnish, Swedish, Turkish, Russian. A row
//! with a missing column does not compile. `{n}`-style placeholders are
//! filled with [`fill`]; a test checks that every translation has the same
//! placeholders as the English text.
//!
//! Texts with a number avoid grammar that depends on it where the language
//! has several plural forms (Russian uses "Label: 5").

use std::sync::atomic::{AtomicU8, Ordering};

pub use fastfind_ntfs::Lang;

static CURRENT: AtomicU8 = AtomicU8::new(0);

/// Sets the language of every later [`tr`] call.
pub fn set(lang: Lang) {
    CURRENT.store(lang.index() as u8, Ordering::Relaxed);
}

/// The language in use.
pub fn lang() -> Lang {
    Lang::ALL
        .get(CURRENT.load(Ordering::Relaxed) as usize)
        .copied()
        .unwrap_or(Lang::En)
}

/// The text `key` in the language in use.
pub fn tr(key: T) -> &'static str {
    key.text(lang())
}

/// `template` with each `{name}` replaced by its value.
pub fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// `n` with the language's digit grouping, e.g. `1,234,567` or `1.234.567`.
pub fn number(n: usize) -> String {
    let digits = n.to_string();
    let sep = lang().group_separator();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 * sep.len_utf8());
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

/// `v` with one decimal and the language's decimal separator.
pub fn decimal1(v: f64) -> String {
    localize_decimal(format!("{v:.1}"))
}

/// Replaces the `.` of an already formatted number by the language's
/// decimal separator.
pub fn localize_decimal(mut s: String) -> String {
    let sep = lang().decimal_separator();
    if sep != '.' {
        s = s.replace('.', &sep.to_string());
    }
    s
}

macro_rules! texts {
    ($( $key:ident => [$($s:expr),+ $(,)?] ),+ $(,)?) => {
        /// A translated text.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum T { $($key),+ }

        const ROWS: &[[&str; Lang::COUNT]] = &[ $([$($s),+]),+ ];

        #[cfg(test)]
        const KEYS: &[T] = &[ $(T::$key),+ ];
    };
}

impl T {
    /// This text in `lang`.
    pub fn text(self, lang: Lang) -> &'static str {
        ROWS[self as usize][lang.index()]
    }
}

texts! {
    // Top bar.
    SearchHint => ["Search files and folders", "Buscar archivos y carpetas", "Rechercher des fichiers et des dossiers", "Dateien und Ordner suchen", "Pesquisar arquivos e pastas", "搜索文件和文件夹", "搜尋檔案和資料夾", "ファイルとフォルダーを検索", "Hae tiedostoja ja kansioita", "Sök filer och mappar", "Dosya ve klasör ara", "Поиск файлов и папок"],
    ClearTip => ["Clear (Esc)", "Borrar (Esc)", "Effacer (Échap)", "Löschen (Esc)", "Limpar (Esc)", "清除 (Esc)", "清除 (Esc)", "クリア (Esc)", "Tyhjennä (Esc)", "Rensa (Esc)", "Temizle (Esc)", "Очистить (Esc)"],
    ModeSubstring => ["Substring", "Contiene", "Contient", "Enthält", "Contém", "包含", "包含", "部分一致", "Sisältää", "Innehåller", "İçerir", "Содержит"],
    ModeWholeWord => ["Whole word", "Palabra completa", "Mot entier", "Ganzes Wort", "Palavra inteira", "全字匹配", "全字相符", "単語単位", "Koko sana", "Hela ord", "Tam sözcük", "Слово целиком"],
    ModeGlob => ["Glob", "Comodines", "Jokers", "Platzhalter", "Curingas", "通配符", "萬用字元", "ワイルドカード", "Jokerimerkit", "Jokertecken", "Joker karakter", "Шаблон"],
    ModeRegex => ["Regex", "Regex", "Regex", "Regex", "Regex", "正则表达式", "規則運算式", "正規表現", "Regex", "Regex", "Regex", "Regex"],
    ModeFuzzy => ["Fuzzy", "Aproximada", "Approximative", "Unscharf", "Aproximada", "模糊", "模糊", "あいまい", "Sumea", "Ungefärlig", "Bulanık", "Нечёткий"],
    MatchCase => ["Match case", "Coincidir mayúsculas y minúsculas", "Respecter la casse", "Groß-/Kleinschreibung beachten", "Diferenciar maiúsculas de minúsculas", "区分大小写", "大小寫須相符", "大文字と小文字を区別", "Sama kirjainkoko", "Matcha gemener/versaler", "Büyük/küçük harf eşleştir", "Учитывать регистр"],
    ToLight => ["Switch to light theme", "Cambiar al tema claro", "Passer au thème clair", "Zum hellen Design wechseln", "Mudar para o tema claro", "切换到浅色主题", "切換至淺色主題", "ライト テーマに切り替え", "Vaihda vaaleaan teemaan", "Byt till ljust tema", "Açık temaya geç", "Включить светлую тему"],
    ToDark => ["Switch to dark theme", "Cambiar al tema oscuro", "Passer au thème sombre", "Zum dunklen Design wechseln", "Mudar para o tema escuro", "切换到深色主题", "切換至深色主題", "ダーク テーマに切り替え", "Vaihda tummaan teemaan", "Byt till mörkt tema", "Koyu temaya geç", "Включить тёмную тему"],
    Settings => ["Settings", "Configuración", "Paramètres", "Einstellungen", "Configurações", "设置", "設定", "設定", "Asetukset", "Inställningar", "Ayarlar", "Параметры"],
    Language => ["Language", "Idioma", "Langue", "Sprache", "Idioma", "语言", "語言", "言語", "Kieli", "Språk", "Dil", "Язык"],
    SameAsWindows => ["Same as Windows", "Igual que Windows", "Identique à Windows", "Wie Windows", "Igual ao Windows", "与 Windows 相同", "與 Windows 相同", "Windows と同じ", "Sama kuin Windowsissa", "Samma som Windows", "Windows ile aynı", "Как в Windows"],
    Theme => ["Theme", "Tema", "Thème", "Design", "Tema", "主题", "主題", "テーマ", "Teema", "Tema", "Tema", "Тема"],
    ThemeLight => ["Light", "Claro", "Clair", "Hell", "Claro", "浅色", "淺色", "ライト", "Vaalea", "Ljust", "Açık", "Светлая"],
    ThemeDark => ["Dark", "Oscuro", "Sombre", "Dunkel", "Escuro", "深色", "深色", "ダーク", "Tumma", "Mörkt", "Koyu", "Тёмная"],

    // Drive list.
    SearchIn => ["Search in", "Buscar en", "Rechercher dans", "Suchen in", "Pesquisar em", "搜索范围", "搜尋範圍", "検索場所", "Hae kohteesta", "Sök i", "Arama konumu", "Искать в"],
    OneDrive => ["1 drive", "1 unidad", "1 lecteur", "1 Laufwerk", "1 unidade", "1 个驱动器", "1 個磁碟機", "1 ドライブ", "1 asema", "1 enhet", "1 sürücü", "1 диск"],
    NDrives => ["{n} drives", "{n} unidades", "{n} lecteurs", "{n} Laufwerke", "{n} unidades", "{n} 个驱动器", "{n} 個磁碟機", "{n} ドライブ", "{n} asemaa", "{n} enheter", "{n} sürücü", "Дисков: {n}"],
    AllDrives => ["All drives", "Todas las unidades", "Tous les lecteurs", "Alle Laufwerke", "Todas as unidades", "所有驱动器", "所有磁碟機", "すべてのドライブ", "Kaikki asemat", "Alla enheter", "Tüm sürücüler", "Все диски"],
    LocalDisk => ["Local Disk", "Disco local", "Disque local", "Lokaler Datenträger", "Disco Local", "本地磁盘", "本機磁碟", "ローカル ディスク", "Paikallinen levy", "Lokal disk", "Yerel Disk", "Локальный диск"],

    // Filter tabs and the line next to them.
    TabAll => ["All", "Todo", "Tout", "Alle", "Tudo", "全部", "全部", "すべて", "Kaikki", "Alla", "Tümü", "Все"],
    TabFolders => ["Folders", "Carpetas", "Dossiers", "Ordner", "Pastas", "文件夹", "資料夾", "フォルダー", "Kansiot", "Mappar", "Klasörler", "Папки"],
    TabDocuments => ["Documents", "Documentos", "Documents", "Dokumente", "Documentos", "文档", "文件", "ドキュメント", "Asiakirjat", "Dokument", "Belgeler", "Документы"],
    TabPictures => ["Pictures", "Imágenes", "Images", "Bilder", "Imagens", "图片", "圖片", "画像", "Kuvat", "Bilder", "Resimler", "Изображения"],
    TabCode => ["Code", "Código", "Code", "Code", "Código", "代码", "程式碼", "コード", "Koodi", "Kod", "Kod", "Код"],
    View => ["View", "Vista", "Affichage", "Ansicht", "Exibir", "查看", "檢視", "表示", "Näytä", "Visa", "Görünüm", "Вид"],
    ViewExtraLarge => ["Extra large icons", "Iconos muy grandes", "Très grandes icônes", "Extra große Symbole", "Ícones extra grandes", "超大图标", "超大圖示", "特大アイコン", "Erittäin suuret kuvakkeet", "Extra stora ikoner", "Çok büyük simgeler", "Огромные значки"],
    ViewLarge => ["Large icons", "Iconos grandes", "Grandes icônes", "Große Symbole", "Ícones grandes", "大图标", "大圖示", "大アイコン", "Suuret kuvakkeet", "Stora ikoner", "Büyük simgeler", "Крупные значки"],
    ViewMedium => ["Medium icons", "Iconos medianos", "Icônes moyennes", "Mittelgroße Symbole", "Ícones médios", "中等图标", "中圖示", "中アイコン", "Keskikokoiset kuvakkeet", "Medelstora ikoner", "Orta boyutlu simgeler", "Обычные значки"],
    ViewSmall => ["Small icons", "Iconos pequeños", "Petites icônes", "Kleine Symbole", "Ícones pequenos", "小图标", "小圖示", "小アイコン", "Pienet kuvakkeet", "Små ikoner", "Küçük simgeler", "Мелкие значки"],
    ViewList => ["List", "Lista", "Liste", "Liste", "Lista", "列表", "清單", "一覧", "Luettelo", "Lista", "Liste", "Список"],
    ViewDetails => ["Details", "Detalles", "Détails", "Details", "Detalhes", "详细信息", "詳細資料", "詳細", "Tiedot", "Detaljerad lista", "Ayrıntılar", "Таблица"],
    TabsDisabledTip => ["Filters combine with Substring, Whole word and Glob searches", "Los filtros se combinan con las búsquedas Contiene, Palabra completa y Comodines", "Les filtres se combinent avec les recherches Contient, Mot entier et Jokers", "Filter lassen sich mit den Suchmodi Enthält, Ganzes Wort und Platzhalter kombinieren", "Os filtros combinam com as pesquisas Contém, Palavra inteira e Curingas", "筛选器可与“包含”“全字匹配”和“通配符”搜索组合使用", "篩選器可與「包含」、「全字相符」和「萬用字元」搜尋搭配使用", "フィルターは「部分一致」「単語単位」「ワイルドカード」の検索と組み合わせて使えます", "Suodattimia voi käyttää hakutavoissa Sisältää, Koko sana ja Jokerimerkit", "Filter kan kombineras med söklägena Innehåller, Hela ord och Jokertecken", "Filtreler İçerir, Tam sözcük ve Joker karakter aramalarıyla birlikte kullanılabilir", "Фильтры работают с режимами «Содержит», «Слово целиком» и «Шаблон»"],
    QueryError => ["Query error: {e}", "Error en la consulta: {e}", "Erreur dans la requête : {e}", "Fehler in der Suchanfrage: {e}", "Erro na consulta: {e}", "查询错误：{e}", "查詢錯誤：{e}", "クエリ エラー: {e}", "Virhe haussa: {e}", "Fel i sökningen: {e}", "Sorgu hatası: {e}", "Ошибка в запросе: {e}"],
    Searching => ["Searching…", "Buscando…", "Recherche…", "Suche läuft…", "Pesquisando…", "正在搜索…", "正在搜尋…", "検索中…", "Haetaan…", "Söker…", "Aranıyor…", "Поиск…"],
    ItemsCount => ["{n} items", "{n} elementos", "{n} éléments", "{n} Elemente", "{n} itens", "{n} 个项目", "{n} 個項目", "{n} 個の項目", "{n} kohdetta", "{n} objekt", "{n} öğe", "Элементов: {n}"],
    OneResult => ["1 result", "1 resultado", "1 résultat", "1 Ergebnis", "1 resultado", "1 个结果", "1 個結果", "1 件の結果", "1 tulos", "1 resultat", "1 sonuç", "Результатов: 1"],
    ResultsCount => ["{n} results", "{n} resultados", "{n} résultats", "{n} Ergebnisse", "{n} resultados", "{n} 个结果", "{n} 個結果", "{n} 件の結果", "{n} tulosta", "{n} resultat", "{n} sonuç", "Результатов: {n}"],

    // Overview pane.
    SearchTips => ["Search tips", "Consejos de búsqueda", "Conseils de recherche", "Suchtipps", "Dicas de pesquisa", "搜索提示", "搜尋提示", "検索のヒント", "Hakuvinkit", "Söktips", "Arama ipuçları", "Советы по поиску"],
    TipsClick => ["Click one to try it.", "Haz clic en uno para probarlo.", "Cliquez sur un exemple pour l’essayer.", "Zum Ausprobieren anklicken.", "Clique em um para experimentar.", "点击任意一项试试。", "按一下任一項試試看。", "クリックして試せます。", "Kokeile napsauttamalla.", "Klicka på ett exempel för att prova.", "Denemek için birine tıklayın.", "Нажмите пример, чтобы попробовать."],
    TipBothWords => ["names containing both words", "nombres que contienen ambas palabras", "noms contenant les deux mots", "Namen, die beide Wörter enthalten", "nomes que contêm as duas palavras", "同时包含两个词的名称", "同時包含兩個詞的名稱", "両方の語を含む名前", "nimet, joissa on molemmat sanat", "namn som innehåller båda orden", "her iki sözcüğü de içeren adlar", "имена, содержащие оба слова"],
    TipExt => ["by file extension", "por extensión de archivo", "par extension de fichier", "nach Dateierweiterung", "por extensão de arquivo", "按文件扩展名", "依副檔名", "拡張子で検索", "tiedostotunnisteen mukaan", "efter filändelse", "dosya uzantısına göre", "по расширению файла"],
    TipFolder => ["inside a folder (a term with \\ matches the path)", "dentro de una carpeta (un término con \\ busca en la ruta)", "dans un dossier (un terme avec \\ porte sur le chemin)", "in einem Ordner (ein Begriff mit \\ durchsucht den Pfad)", "dentro de uma pasta (um termo com \\ pesquisa no caminho)", "在某个文件夹内（含 \\ 的词会匹配路径）", "在某個資料夾內（含 \\ 的字詞會比對路徑）", "フォルダー内を検索（\\ を含む語はパスに一致）", "kansion sisältä (termi, jossa on \\, haetaan polusta)", "i en mapp (en term med \\ matchar sökvägen)", "bir klasörün içinde (\\ içeren terim yolda aranır)", "внутри папки (слово с \\ ищется в пути)"],
    TipPath => ["anywhere in the full path", "en cualquier parte de la ruta completa", "n’importe où dans le chemin complet", "irgendwo im vollständigen Pfad", "em qualquer parte do caminho completo", "完整路径中的任意位置", "完整路徑中的任何位置", "完全なパスのどこかに一致", "missä tahansa koko polussa", "var som helst i hela sökvägen", "tam yolun herhangi bir yerinde", "в любом месте полного пути"],
    TipPhrase => ["an exact phrase", "una frase exacta", "une expression exacte", "eine genaue Wortfolge", "uma frase exata", "完全匹配的短语", "完全相符的詞組", "完全一致するフレーズ", "tarkka fraasi", "en exakt fras", "tam ifade", "точная фраза"],
    TipEither => ["either word", "cualquiera de las palabras", "l’un ou l’autre mot", "eines der beiden Wörter", "qualquer uma das palavras", "任意一个词", "任一個詞", "どちらかの語", "jompikumpi sana", "något av orden", "sözcüklerden herhangi biri", "любое из слов"],
    TipNot => ["leave out a word", "excluir una palabra", "exclure un mot", "ein Wort ausschließen", "excluir uma palavra", "排除某个词", "排除某個詞", "語を除外", "jätä sana pois", "uteslut ett ord", "bir sözcüğü hariç tut", "исключить слово"],
    TipWildcard => ["a wildcard over the whole name", "un comodín sobre el nombre completo", "un joker sur le nom entier", "ein Platzhalter für den ganzen Namen", "um curinga sobre o nome inteiro", "对整个名称使用通配符", "對整個名稱使用萬用字元", "名前全体に対するワイルドカード", "jokerimerkki koko nimelle", "ett jokertecken över hela namnet", "adın tamamı için joker karakter", "шаблон для всего имени"],
    TipRegex => ["a regular expression", "una expresión regular", "une expression régulière", "ein regulärer Ausdruck", "uma expressão regular", "正则表达式", "規則運算式", "正規表現", "säännöllinen lauseke", "ett reguljärt uttryck", "düzenli ifade", "регулярное выражение"],
    Results => ["Results", "Resultados", "Résultats", "Ergebnisse", "Resultados", "结果", "結果", "結果", "Tulokset", "Resultat", "Sonuçlar", "Результаты"],
    FoundIn => ["found in {ms} ms among {n} names", "encontrados en {ms} ms entre {n} nombres", "trouvés en {ms} ms parmi {n} noms", "gefunden in {ms} ms unter {n} Namen", "encontrados em {ms} ms entre {n} nomes", "在 {n} 个名称中用时 {ms} 毫秒", "在 {n} 個名稱中耗時 {ms} 毫秒", "{n} 件の名前から {ms} ミリ秒で検索", "löytyi {ms} ms:ssa {n} nimen joukosta", "hittades på {ms} ms bland {n} namn", "{n} ad arasında {ms} ms içinde bulundu", "найдено за {ms} мс среди {n} имён"],
    Files => ["Files", "Archivos", "Fichiers", "Dateien", "Arquivos", "文件", "檔案", "ファイル", "Tiedostot", "Filer", "Dosyalar", "Файлы"],
    ByDrive => ["By drive", "Por unidad", "Par lecteur", "Nach Laufwerk", "Por unidade", "按驱动器", "依磁碟機", "ドライブ別", "Asemittain", "Per enhet", "Sürücüye göre", "По дискам"],
    SelectHint => ["Select a result to see its size, date and actions.", "Selecciona un resultado para ver su tamaño, fecha y acciones.", "Sélectionnez un résultat pour voir sa taille, sa date et les actions.", "Wählen Sie ein Ergebnis aus, um Größe, Datum und Aktionen zu sehen.", "Selecione um resultado para ver tamanho, data e ações.", "选择一个结果以查看其大小、日期和操作。", "選取一個結果以檢視其大小、日期和動作。", "結果を選択すると、サイズ、日付、操作が表示されます。", "Valitse tulos nähdäksesi sen koon, päivämäärän ja toiminnot.", "Välj ett resultat för att se storlek, datum och åtgärder.", "Boyutunu, tarihini ve eylemleri görmek için bir sonuç seçin.", "Выберите результат, чтобы увидеть размер, дату и действия."],
    Move => ["move", "desplazarse", "naviguer", "navigieren", "navegar", "移动", "移動", "移動", "siirry", "flytta", "gezin", "переход"],

    // Details pane.
    FileFolder => ["File folder", "Carpeta de archivos", "Dossier de fichiers", "Dateiordner", "Pasta de arquivos", "文件夹", "檔案資料夾", "ファイル フォルダー", "Tiedostokansio", "Filmapp", "Dosya klasörü", "Папка с файлами"],
    ExtFile => ["{x} File", "Archivo {x}", "Fichier {x}", "{x}-Datei", "Arquivo {x}", "{x} 文件", "{x} 檔案", "{x} ファイル", "{x}-tiedosto", "{x}-fil", "{x} Dosyası", "Файл «{x}»"],
    File => ["File", "Archivo", "Fichier", "Datei", "Arquivo", "文件", "檔案", "ファイル", "Tiedosto", "Fil", "Dosya", "Файл"],
    Location => ["Location", "Ubicación", "Emplacement", "Speicherort", "Local", "位置", "位置", "場所", "Sijainti", "Plats", "Konum", "Расположение"],
    Size => ["Size", "Tamaño", "Taille", "Größe", "Tamanho", "大小", "大小", "サイズ", "Koko", "Storlek", "Boyut", "Размер"],
    SizeBytes => ["{s} ({n} bytes)", "{s} ({n} bytes)", "{s} ({n} octets)", "{s} ({n} Bytes)", "{s} ({n} bytes)", "{s}（{n} 字节）", "{s}（{n} 位元組）", "{s} ({n} バイト)", "{s} ({n} tavua)", "{s} ({n} byte)", "{s} ({n} bayt)", "{s} ({n} байт)"],
    DateModified => ["Date modified", "Fecha de modificación", "Modifié le", "Änderungsdatum", "Data de modificação", "修改日期", "修改日期", "更新日時", "Muokattu", "Senast ändrad", "Değiştirme tarihi", "Дата изменения"],
    Open => ["Open", "Abrir", "Ouvrir", "Öffnen", "Abrir", "打开", "開啟", "開く", "Avaa", "Öppna", "Aç", "Открыть"],
    OpenLocation => ["Open file location", "Abrir ubicación del archivo", "Ouvrir l’emplacement du fichier", "Dateispeicherort öffnen", "Abrir local do arquivo", "打开文件所在位置", "開啟檔案位置", "ファイルの場所を開く", "Avaa tiedostosijainti", "Öppna filens plats", "Dosya konumunu aç", "Открыть расположение файла"],
    CopyPath => ["Copy path", "Copiar ruta", "Copier le chemin", "Pfad kopieren", "Copiar caminho", "复制路径", "複製路徑", "パスをコピー", "Kopioi polku", "Kopiera sökväg", "Yolu kopyala", "Копировать путь"],

    // Status bar.
    StLoading => ["Loading the index", "Cargando el índice", "Chargement de l’index", "Index wird geladen", "Carregando o índice", "正在加载索引", "正在載入索引", "インデックスを読み込み中", "Ladataan indeksiä", "Läser in indexet", "Dizin yükleniyor", "Загрузка индекса"],
    StUpToDate => ["Index up to date", "Índice actualizado", "Index à jour", "Index ist aktuell", "Índice atualizado", "索引已是最新", "索引已是最新", "インデックスは最新", "Indeksi on ajan tasalla", "Indexet är aktuellt", "Dizin güncel", "Индекс актуален"],
    StUpdating => ["Updating the index", "Actualizando el índice", "Mise à jour de l’index", "Index wird aktualisiert", "Atualizando o índice", "正在更新索引", "正在更新索引", "インデックスを更新中", "Päivitetään indeksiä", "Uppdaterar indexet", "Dizin güncelleniyor", "Обновление индекса"],
    StSaved => ["Saved index, not updating", "Índice guardado, sin actualizar", "Index enregistré, non mis à jour", "Gespeicherter Index, keine Aktualisierung", "Índice salvo, sem atualização", "已保存的索引，未更新", "已儲存的索引，未更新", "保存済みインデックス（更新なし）", "Tallennettu indeksi, ei päivity", "Sparat index, uppdateras inte", "Kayıtlı dizin, güncellenmiyor", "Сохранённый индекс, не обновляется"],
    StFailed => ["A drive could not be indexed", "No se pudo indexar una unidad", "Un lecteur n’a pas pu être indexé", "Ein Laufwerk konnte nicht indiziert werden", "Não foi possível indexar uma unidade", "有驱动器无法建立索引", "有磁碟機無法建立索引", "インデックスを作成できないドライブがあります", "Asemaa ei voitu indeksoida", "En enhet kunde inte indexeras", "Bir sürücü dizine eklenemedi", "Не удалось проиндексировать диск"],
    HintClear => ["clear", "borrar", "effacer", "löschen", "limpar", "清除", "清除", "クリア", "tyhjennä", "rensa", "temizle", "очистить"],
    HintReveal => ["show in folder", "mostrar en carpeta", "afficher dans le dossier", "im Ordner anzeigen", "mostrar na pasta", "在文件夹中显示", "在資料夾中顯示", "フォルダーに表示", "näytä kansiossa", "visa i mapp", "klasörde göster", "показать в папке"],
    HintOpen => ["open", "abrir", "ouvrir", "öffnen", "abrir", "打开", "開啟", "開く", "avaa", "öppna", "aç", "открыть"],
    RestartAdmin => ["Restart as administrator", "Reiniciar como administrador", "Redémarrer en tant qu’administrateur", "Als Administrator neu starten", "Reiniciar como administrador", "以管理员身份重新启动", "以系統管理員身分重新啟動", "管理者として再起動", "Käynnistä uudelleen järjestelmänvalvojana", "Starta om som administratör", "Yönetici olarak yeniden başlat", "Перезапустить от имени администратора"],
    RestartTip => ["Keeps the index live from the NTFS change journal and indexes new drives. Reading the journal and the master file table needs administrator rights.", "Mantiene el índice al día con el diario de cambios de NTFS e indexa las unidades nuevas. Leer el diario y la tabla maestra de archivos requiere derechos de administrador.", "Maintient l’index à jour grâce au journal des modifications NTFS et indexe les nouveaux lecteurs. La lecture du journal et de la table de fichiers maîtres nécessite des droits d’administrateur.", "Hält den Index über das NTFS-Änderungsjournal aktuell und indiziert neue Laufwerke. Zum Lesen des Journals und der Master File Table sind Administratorrechte nötig.", "Mantém o índice atualizado pelo diário de alterações do NTFS e indexa novas unidades. Ler o diário e a tabela de arquivos mestre exige direitos de administrador.", "通过 NTFS 更改日志让索引保持最新，并为新驱动器建立索引。读取日志和主文件表需要管理员权限。", "透過 NTFS 變更日誌讓索引保持最新，並為新磁碟機建立索引。讀取日誌和主檔案表需要系統管理員權限。", "NTFS 変更ジャーナルでインデックスを最新に保ち、新しいドライブのインデックスを作成します。ジャーナルとマスター ファイル テーブルの読み取りには管理者権限が必要です。", "Pitää indeksin ajan tasalla NTFS-muutoslokin avulla ja indeksoi uudet asemat. Lokin ja päätiedostotaulun lukeminen vaatii järjestelmänvalvojan oikeudet.", "Håller indexet aktuellt via NTFS-ändringsjournalen och indexerar nya enheter. Att läsa journalen och huvudfiltabellen kräver administratörsrättigheter.", "Dizini NTFS değişiklik günlüğüyle güncel tutar ve yeni sürücüleri dizine ekler. Günlüğü ve ana dosya tablosunu okumak için yönetici hakları gerekir.", "Поддерживает индекс в актуальном состоянии по журналу изменений NTFS и индексирует новые диски. Для чтения журнала и главной таблицы файлов нужны права администратора."],
    NotRestarted => ["Not restarted: {e}", "No se reinició: {e}", "Non redémarré : {e}", "Nicht neu gestartet: {e}", "Não reiniciado: {e}", "未重新启动：{e}", "未重新啟動：{e}", "再起動できませんでした: {e}", "Ei käynnistetty uudelleen: {e}", "Startades inte om: {e}", "Yeniden başlatılamadı: {e}", "Не перезапущено: {e}"],

    // Empty list.
    LoadingIndex => ["Loading the index…", "Cargando el índice…", "Chargement de l’index…", "Index wird geladen…", "Carregando o índice…", "正在加载索引…", "正在載入索引…", "インデックスを読み込み中…", "Ladataan indeksiä…", "Läser in indexet…", "Dizin yükleniyor…", "Загрузка индекса…"],
    NothingIndexed => ["Nothing indexed yet", "Aún no hay nada indexado", "Rien n’est encore indexé", "Noch nichts indiziert", "Nada indexado ainda", "尚未建立任何索引", "尚未建立任何索引", "まだインデックスがありません", "Mitään ei ole vielä indeksoitu", "Inget har indexerats ännu", "Henüz dizine eklenen bir şey yok", "Пока ничего не проиндексировано"],
    NoDrives => ["No drives indexed", "No hay unidades indexadas", "Aucun lecteur indexé", "Keine Laufwerke indiziert", "Nenhuma unidade indexada", "没有已建立索引的驱动器", "沒有已建立索引的磁碟機", "インデックス済みのドライブがありません", "Asemia ei ole indeksoitu", "Inga enheter har indexerats", "Dizine eklenmiş sürücü yok", "Нет проиндексированных дисков"],
    NoResults => ["No results", "Sin resultados", "Aucun résultat", "Keine Ergebnisse", "Nenhum resultado", "没有结果", "沒有結果", "結果なし", "Ei tuloksia", "Inga resultat", "Sonuç yok", "Нет результатов"],
    NothingMatches => ["Nothing among {n} names matches this search.", "Ninguno de los {n} nombres coincide con esta búsqueda.", "Aucun des {n} noms ne correspond à cette recherche.", "Keiner der {n} Namen passt zu dieser Suche.", "Nenhum dos {n} nomes corresponde a esta pesquisa.", "{n} 个名称中没有与此搜索匹配的项。", "{n} 個名稱中沒有符合此搜尋的項目。", "{n} 件の名前の中に、この検索に一致するものはありません。", "Mikään {n} nimestä ei vastaa tätä hakua.", "Inget av {n} namn matchar den här sökningen.", "{n} ad arasında bu aramayla eşleşen yok.", "Среди {n} имён нет совпадений с этим запросом."],

    // Result list.
    ColName => ["Name", "Nombre", "Nom", "Name", "Nome", "名称", "名稱", "名前", "Nimi", "Namn", "Ad", "Имя"],
    ColPath => ["Path", "Ruta", "Chemin", "Pfad", "Caminho", "路径", "路徑", "パス", "Polku", "Sökväg", "Yol", "Путь"],
    ColModified => ["Modified", "Modificado", "Modifié", "Geändert", "Modificado", "修改时间", "修改時間", "更新日時", "Muokattu", "Ändrad", "Değiştirilme", "Изменён"],
    SizeDateTip => ["Read for the rows on screen. Sorting by size or date would need them for every file.", "Se leen para las filas en pantalla. Ordenar por tamaño o fecha requeriría leerlos para todos los archivos.", "Lus pour les lignes affichées. Trier par taille ou par date demanderait de les lire pour tous les fichiers.", "Wird für die sichtbaren Zeilen gelesen. Zum Sortieren nach Größe oder Datum müssten sie für jede Datei gelesen werden.", "Lidos para as linhas na tela. Ordenar por tamanho ou data exigiria lê-los para todos os arquivos.", "仅为屏幕上的行读取。按大小或日期排序需要为每个文件读取这些信息。", "僅為畫面上的資料列讀取。依大小或日期排序需要為每個檔案讀取這些資訊。", "画面に表示されている行についてのみ読み取ります。サイズや日付で並べ替えるには、すべてのファイルについて読み取る必要があります。", "Luetaan näytöllä näkyville riveille. Koon tai päivämäärän mukaan lajittelu vaatisi ne jokaiselle tiedostolle.", "Läses för raderna som visas. Att sortera efter storlek eller datum skulle kräva dem för varje fil.", "Ekrandaki satırlar için okunur. Boyuta veya tarihe göre sıralamak için her dosyada okunmaları gerekir.", "Читаются для строк на экране. Для сортировки по размеру или дате их пришлось бы читать для каждого файла."],
    OpenContaining => ["Open containing folder", "Abrir carpeta contenedora", "Ouvrir le dossier parent", "Übergeordneten Ordner öffnen", "Abrir pasta do arquivo", "打开所在文件夹", "開啟所在資料夾", "含まれているフォルダーを開く", "Avaa sisältävä kansio", "Öppna innehållande mapp", "İçeren klasörü aç", "Открыть содержащую папку"],
    CopyFullPath => ["Copy full path", "Copiar ruta completa", "Copier le chemin complet", "Vollständigen Pfad kopieren", "Copiar caminho completo", "复制完整路径", "複製完整路徑", "完全なパスをコピー", "Kopioi koko polku", "Kopiera fullständig sökväg", "Tam yolu kopyala", "Копировать полный путь"],
    CopyName => ["Copy name", "Copiar nombre", "Copier le nom", "Namen kopieren", "Copiar nome", "复制名称", "複製名稱", "名前をコピー", "Kopioi nimi", "Kopiera namn", "Adı kopyala", "Копировать имя"],

    // Messages after an action.
    Opened => ["Opened {p}", "Se abrió {p}", "{p} ouvert", "{p} geöffnet", "Aberto: {p}", "已打开 {p}", "已開啟 {p}", "{p} を開きました", "Avattu: {p}", "Öppnade {p}", "Açıldı: {p}", "Открыто: {p}"],
    Showing => ["Showing {p}", "Mostrando {p}", "Affichage de {p}", "{p} wird angezeigt", "Mostrando {p}", "正在显示 {p}", "正在顯示 {p}", "{p} を表示しています", "Näytetään: {p}", "Visar {p}", "Gösteriliyor: {p}", "Показано: {p}"],
    CopiedPath => ["Copied path", "Ruta copiada", "Chemin copié", "Pfad kopiert", "Caminho copiado", "已复制路径", "已複製路徑", "パスをコピーしました", "Polku kopioitu", "Sökvägen kopierad", "Yol kopyalandı", "Путь скопирован"],
    CopiedName => ["Copied name", "Nombre copiado", "Nom copié", "Name kopiert", "Nome copiado", "已复制名称", "已複製名稱", "名前をコピーしました", "Nimi kopioitu", "Namnet kopierat", "Ad kopyalandı", "Имя скопировано"],
    CouldNotOpen => ["Could not open {p}: {e}", "No se pudo abrir {p}: {e}", "Impossible d’ouvrir {p} : {e}", "{p} konnte nicht geöffnet werden: {e}", "Não foi possível abrir {p}: {e}", "无法打开 {p}：{e}", "無法開啟 {p}：{e}", "{p} を開けませんでした: {e}", "Kohdetta {p} ei voitu avata: {e}", "Det gick inte att öppna {p}: {e}", "{p} açılamadı: {e}", "Не удалось открыть {p}: {e}"],

    // State of a drive, under its name.
    VsWalked => ["walked", "recorrida", "parcouru", "durchsucht", "percorrida", "已遍历", "已巡覽", "走査済み", "selattu", "genomsökt", "tarandı", "просканирован"],
    VsWalkedTip => ["No access to the change journal (not elevated, or no journal): the folders are walked again after files change, at most every 30 s or 10x the walk time.", "Sin acceso al diario de cambios (sin derechos de administrador o sin diario): las carpetas se vuelven a recorrer cuando cambian los archivos, como máximo cada 30 s o 10 veces la duración del recorrido.", "Pas d’accès au journal des modifications (pas de droits d’administrateur ou pas de journal) : les dossiers sont reparcourus après une modification de fichiers, au plus toutes les 30 s ou 10 fois la durée du parcours.", "Kein Zugriff auf das Änderungsjournal (keine Administratorrechte oder kein Journal): Die Ordner werden nach Dateiänderungen erneut durchsucht, höchstens alle 30 s oder nach dem 10-Fachen der Suchdauer.", "Sem acesso ao diário de alterações (sem direitos de administrador ou sem diário): as pastas são percorridas de novo quando os arquivos mudam, no máximo a cada 30 s ou 10 vezes o tempo da varredura.", "无法访问更改日志（没有管理员权限或没有日志）：文件更改后会重新遍历文件夹，最多每 30 秒或遍历用时的 10 倍进行一次。", "無法存取變更日誌（沒有系統管理員權限或沒有日誌）：檔案變更後會重新巡覽資料夾，最多每 30 秒或巡覽時間的 10 倍進行一次。", "変更ジャーナルにアクセスできません（管理者権限がないか、ジャーナルがありません）。ファイルの変更後にフォルダーを再走査します（最短で 30 秒または走査時間の 10 倍の間隔）。", "Muutoslokiin ei ole pääsyä (ei järjestelmänvalvojan oikeuksia tai lokia ei ole): kansiot selataan uudelleen tiedostojen muututtua, enintään 30 s:n tai 10-kertaisen selausajan välein.", "Ingen åtkomst till ändringsjournalen (inga administratörsrättigheter eller ingen journal): mapparna söks igenom igen när filer ändras, som mest var 30:e sekund eller 10 gånger genomsökningstiden.", "Değişiklik günlüğüne erişim yok (yönetici hakları yok veya günlük yok): dosyalar değişince klasörler yeniden taranır; en sık 30 saniyede bir veya tarama süresinin 10 katı aralıkla.", "Нет доступа к журналу изменений (нет прав администратора или журнала): папки сканируются заново после изменения файлов, не чаще чем раз в 30 с или в 10 раз дольше времени сканирования."],
    VsLive => ["live", "en vivo", "en direct", "live", "ao vivo", "实时", "即時", "リアルタイム", "reaaliaikainen", "live", "canlı", "актуален"],
    VsLiveTip => ["Kept current from the NTFS change journal", "Se mantiene al día con el diario de cambios de NTFS", "Tenu à jour grâce au journal des modifications NTFS", "Wird über das NTFS-Änderungsjournal aktuell gehalten", "Mantido atualizado pelo diário de alterações do NTFS", "通过 NTFS 更改日志保持最新", "透過 NTFS 變更日誌保持最新", "NTFS 変更ジャーナルで最新の状態を維持", "Pidetään ajan tasalla NTFS-muutoslokin avulla", "Hålls aktuellt via NTFS-ändringsjournalen", "NTFS değişiklik günlüğüyle güncel tutulur", "Обновляется по журналу изменений NTFS"],
    VsCatchingUp => ["catching up", "poniéndose al día", "rattrapage", "holt auf", "atualizando", "正在同步", "正在同步", "更新を適用中", "päivitetään", "hämtar ikapp", "güncelleniyor", "догоняет"],
    VsCatchingUpTip => ["Applying changes made since the index was saved", "Aplicando los cambios hechos desde que se guardó el índice", "Application des modifications effectuées depuis l’enregistrement de l’index", "Änderungen seit dem Speichern des Index werden übernommen", "Aplicando as alterações feitas desde que o índice foi salvo", "正在应用自索引保存以来的更改", "正在套用自索引儲存以來的變更", "インデックスの保存後に行われた変更を適用しています", "Otetaan käyttöön indeksin tallentamisen jälkeen tehdyt muutokset", "Tillämpar ändringar som gjorts sedan indexet sparades", "Dizin kaydedildikten sonra yapılan değişiklikler uygulanıyor", "Применяются изменения, сделанные после сохранения индекса"],
    VsIndexing => ["indexing", "indexando", "indexation", "wird indiziert", "indexando", "正在建立索引", "正在建立索引", "インデックス作成中", "indeksoidaan", "indexerar", "dizine ekleniyor", "индексируется"],
    VsIndexingTip => ["Building the index (master file table, or a folder walk)", "Creando el índice (tabla maestra de archivos o recorrido de carpetas)", "Construction de l’index (table de fichiers maîtres ou parcours des dossiers)", "Index wird erstellt (Master File Table oder Ordnerdurchlauf)", "Criando o índice (tabela de arquivos mestre ou varredura de pastas)", "正在建立索引（主文件表或遍历文件夹）", "正在建立索引（主檔案表或巡覽資料夾）", "インデックスを作成中（マスター ファイル テーブルまたはフォルダーの走査）", "Luodaan indeksiä (päätiedostotaulu tai kansioiden selaus)", "Skapar indexet (huvudfiltabellen eller mappgenomsökning)", "Dizin oluşturuluyor (ana dosya tablosu veya klasör taraması)", "Создаётся индекс (главная таблица файлов или обход папок)"],
    VsSaved => ["saved {age}", "guardado {age}", "enregistré {age}", "gespeichert {age}", "salvo {age}", "{age}保存", "{age}儲存", "{age}保存", "tallennettu {age}", "sparat {age}", "{age} kaydedildi", "сохранён {age}"],
    VsSavedTip => ["Saved index, not updated: changes since then are not shown. Restart as administrator to keep it live.", "Índice guardado, no actualizado: los cambios posteriores no se muestran. Reinicia como administrador para mantenerlo al día.", "Index enregistré, non mis à jour : les modifications ultérieures ne sont pas affichées. Redémarrez en tant qu’administrateur pour le tenir à jour.", "Gespeicherter Index, nicht aktualisiert: Spätere Änderungen werden nicht angezeigt. Starten Sie als Administrator neu, um ihn aktuell zu halten.", "Índice salvo, não atualizado: as alterações posteriores não aparecem. Reinicie como administrador para mantê-lo atualizado.", "已保存的索引，未更新：此后的更改不会显示。以管理员身份重新启动可保持实时更新。", "已儲存的索引，未更新：之後的變更不會顯示。以系統管理員身分重新啟動即可保持即時更新。", "保存済みのインデックスで、更新されていません。保存後の変更は表示されません。最新の状態を保つには、管理者として再起動してください。", "Tallennettu indeksi, ei päivitetty: sen jälkeen tehdyt muutokset eivät näy. Käynnistä uudelleen järjestelmänvalvojana, niin se pysyy ajan tasalla.", "Sparat index, inte uppdaterat: senare ändringar visas inte. Starta om som administratör för att hålla det aktuellt.", "Kayıtlı dizin, güncellenmedi: sonraki değişiklikler gösterilmez. Güncel tutmak için yönetici olarak yeniden başlatın.", "Сохранённый индекс, не обновлялся: более поздние изменения не показаны. Перезапустите от имени администратора, чтобы он оставался актуальным."],
    VsFailed => ["failed", "error", "échec", "fehlgeschlagen", "falhou", "失败", "失敗", "失敗", "epäonnistui", "misslyckades", "başarısız", "ошибка"],
    JustNow => ["just now", "ahora mismo", "à l’instant", "gerade eben", "agora mesmo", "刚刚", "剛剛", "たった今", "juuri nyt", "nyss", "az önce", "только что"],
    MinAgo => ["{n} min ago", "hace {n} min", "il y a {n} min", "vor {n} Min.", "há {n} min", "{n} 分钟前", "{n} 分鐘前", "{n} 分前", "{n} min sitten", "för {n} min sedan", "{n} dk önce", "{n} мин назад"],
    HoursAgo => ["{n} h ago", "hace {n} h", "il y a {n} h", "vor {n} Std.", "há {n} h", "{n} 小时前", "{n} 小時前", "{n} 時間前", "{n} h sitten", "för {n} tim sedan", "{n} sa önce", "{n} ч назад"],
    DaysAgo => ["{n} days ago", "hace {n} días", "il y a {n} jours", "vor {n} Tagen", "há {n} dias", "{n} 天前", "{n} 天前", "{n} 日前", "{n} pv sitten", "för {n} dagar sedan", "{n} gün önce", "{n} дн. назад"],
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `{name}` placeholders of a text, sorted.
    fn placeholders(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = s;
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                break;
            };
            out.push(rest[start..start + len + 1].to_string());
            rest = &rest[start + len + 1..];
        }
        out.sort();
        out
    }

    #[test]
    fn every_text_exists_in_every_language_with_the_same_placeholders() {
        assert_eq!(KEYS.len(), ROWS.len());
        for &key in KEYS {
            let english = placeholders(key.text(Lang::En));
            for lang in Lang::ALL {
                let text = key.text(lang);
                assert!(!text.trim().is_empty(), "{key:?} is empty in {lang:?}");
                assert_eq!(
                    placeholders(text),
                    english,
                    "{key:?} in {lang:?}: placeholders differ from English"
                );
                assert!(!text.contains('\n'), "{key:?} in {lang:?} has a line break");
            }
        }
    }

    #[test]
    fn fill_replaces_named_placeholders() {
        assert_eq!(
            fill(
                "found in {ms} ms among {n} names",
                &[("ms", "3.2"), ("n", "10")]
            ),
            "found in 3.2 ms among 10 names"
        );
        assert_eq!(fill("no placeholders", &[("n", "1")]), "no placeholders");
    }

    #[test]
    fn numbers_follow_the_language() {
        set(Lang::En);
        assert_eq!(number(1_234_567), "1,234,567");
        assert_eq!(number(999), "999");
        assert_eq!(decimal1(3.24), "3.2");
        set(Lang::De);
        assert_eq!(number(1_234_567), "1.234.567");
        assert_eq!(decimal1(3.24), "3,2");
        set(Lang::Fr);
        assert_eq!(number(12_345), "12\u{A0}345");
        set(Lang::En);
    }
}

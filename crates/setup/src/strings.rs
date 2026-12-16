//! Setup's messages in every supported language, in `Lang::ALL` order:
//! English, Spanish, French, German, Portuguese (Brazil), Chinese
//! (Simplified), Chinese (Traditional), Japanese, Finnish, Swedish, Turkish,
//! Russian. Setup follows the Windows display language. Technical error
//! details that follow a message stay in English.

use std::sync::OnceLock;

use fastfind_ntfs::Lang;

/// A translated message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S {
    Title,
    SetupFailed,
    UninstallFailed,
    CloseAndRetry,
    RunningNothingRemoved,
    ConfirmRemove,
    Removed,
    Installed,
}

const ROWS: [[&str; Lang::COUNT]; 8] = [
    ["fastfind setup", "Instalación de fastfind", "Installation de fastfind", "fastfind-Setup", "Instalação do fastfind", "fastfind 安装程序", "fastfind 安裝程式", "fastfind セットアップ", "fastfind-asennus", "fastfind-installation", "fastfind kurulumu", "Установка fastfind"],
    ["Setup did not finish.", "La instalación no se completó.", "L’installation ne s’est pas terminée.", "Die Installation wurde nicht abgeschlossen.", "A instalação não foi concluída.", "安装未完成。", "安裝未完成。", "セットアップは完了しませんでした。", "Asennus ei valmistunut.", "Installationen slutfördes inte.", "Kurulum tamamlanmadı.", "Установка не завершена."],
    ["Uninstall did not finish.", "La desinstalación no se completó.", "La désinstallation ne s’est pas terminée.", "Die Deinstallation wurde nicht abgeschlossen.", "A desinstalação não foi concluída.", "卸载未完成。", "解除安裝未完成。", "アンインストールは完了しませんでした。", "Asennuksen poisto ei valmistunut.", "Avinstallationen slutfördes inte.", "Kaldırma tamamlanmadı.", "Удаление не завершено."],
    ["fastfind could not be replaced. Close it if it is open and run setup again.", "No se pudo reemplazar fastfind. Ciérralo si está abierto y vuelve a ejecutar la instalación.", "fastfind n’a pas pu être remplacé. Fermez-le s’il est ouvert et relancez l’installation.", "fastfind konnte nicht ersetzt werden. Schließen Sie es, falls es geöffnet ist, und führen Sie das Setup erneut aus.", "Não foi possível substituir o fastfind. Feche-o se estiver aberto e execute a instalação novamente.", "无法替换 fastfind。如果它正在运行，请先关闭，然后重新运行安装程序。", "無法取代 fastfind。如果它正在執行，請先關閉，然後重新執行安裝程式。", "fastfind を置き換えられませんでした。開いている場合は閉じてから、もう一度セットアップを実行してください。", "fastfindia ei voitu korvata. Sulje se, jos se on auki, ja suorita asennus uudelleen.", "fastfind kunde inte ersättas. Stäng det om det är öppet och kör installationen igen.", "fastfind değiştirilemedi. Açıksa kapatın ve kurulumu yeniden çalıştırın.", "Не удалось заменить fastfind. Закройте программу, если она открыта, и запустите установку снова."],
    ["fastfind is running. Close it and try again. Nothing was removed.", "fastfind se está ejecutando. Ciérralo e inténtalo de nuevo. No se eliminó nada.", "fastfind est en cours d’exécution. Fermez-le et réessayez. Rien n’a été supprimé.", "fastfind wird gerade ausgeführt. Schließen Sie es und versuchen Sie es erneut. Es wurde nichts entfernt.", "O fastfind está em execução. Feche-o e tente novamente. Nada foi removido.", "fastfind 正在运行。请关闭后重试。未删除任何内容。", "fastfind 正在執行。請關閉後再試一次。未移除任何項目。", "fastfind が実行中です。閉じてからもう一度お試しください。何も削除されていません。", "fastfind on käynnissä. Sulje se ja yritä uudelleen. Mitään ei poistettu.", "fastfind körs. Stäng det och försök igen. Ingenting togs bort.", "fastfind çalışıyor. Kapatıp yeniden deneyin. Hiçbir şey kaldırılmadı.", "fastfind запущен. Закройте программу и повторите попытку. Ничего не удалено."],
    ["Remove fastfind and its saved indexes and settings?", "¿Quitar fastfind y sus índices y ajustes guardados?", "Supprimer fastfind ainsi que ses index et paramètres enregistrés ?", "fastfind sowie die gespeicherten Indizes und Einstellungen entfernen?", "Remover o fastfind e seus índices e configurações salvos?", "要删除 fastfind 及其保存的索引和设置吗？", "要移除 fastfind 及其儲存的索引和設定嗎？", "fastfind と、保存されたインデックスおよび設定を削除しますか？", "Poistetaanko fastfind sekä sen tallennetut indeksit ja asetukset?", "Vill du ta bort fastfind och dess sparade index och inställningar?", "fastfind ile kayıtlı dizinleri ve ayarları kaldırılsın mı?", "Удалить fastfind вместе с сохранёнными индексами и параметрами?"],
    ["fastfind was removed.", "fastfind se ha quitado.", "fastfind a été supprimé.", "fastfind wurde entfernt.", "O fastfind foi removido.", "fastfind 已删除。", "fastfind 已移除。", "fastfind を削除しました。", "fastfind poistettiin.", "fastfind har tagits bort.", "fastfind kaldırıldı.", "fastfind удалён."],
    ["fastfind {v} is installed. Open it from the Start menu.", "fastfind {v} está instalado. Ábrelo desde el menú Inicio.", "fastfind {v} est installé. Ouvrez-le depuis le menu Démarrer.", "fastfind {v} ist installiert. Öffnen Sie es über das Startmenü.", "O fastfind {v} está instalado. Abra-o pelo menu Iniciar.", "fastfind {v} 已安装。请从“开始”菜单打开。", "fastfind {v} 已安裝。請從 [開始] 功能表開啟。", "fastfind {v} をインストールしました。スタート メニューから開けます。", "fastfind {v} on asennettu. Avaa se Käynnistä-valikosta.", "fastfind {v} är installerat. Öppna det från Start-menyn.", "fastfind {v} kuruldu. Başlat menüsünden açabilirsiniz.", "fastfind {v} установлен. Откройте его из меню «Пуск»."],
];

/// The Windows display language if setup is translated into it, else English.
fn lang() -> Lang {
    static LANG: OnceLock<Lang> = OnceLock::new();
    *LANG.get_or_init(|| Lang::from_langid(fastfind_ntfs::ui_language_id()).unwrap_or(Lang::En))
}

/// The message in the language in use.
pub fn s(key: S) -> &'static str {
    ROWS[key as usize][lang().index()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_exists_in_every_language() {
        for (k, row) in ROWS.iter().enumerate() {
            for (l, text) in row.iter().enumerate() {
                assert!(!text.trim().is_empty(), "message {k} language {l}");
                assert_eq!(
                    text.contains("{v}"),
                    row[0].contains("{v}"),
                    "message {k} language {l}: version placeholder"
                );
            }
        }
        assert_eq!(S::Installed as usize, ROWS.len() - 1);
    }
}

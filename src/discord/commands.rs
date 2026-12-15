use serenity::builder::{CreateCommand, CreateCommandOption};
use serenity::model::application::CommandOptionType;

pub fn build_commands() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("play")
            .description("Putar lagu atau playlist (YouTube, Spotify, Apple Music)")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "query",
                    "Judul lagu atau URL (YouTube, Spotify, Apple Music)",
                )
                .set_autocomplete(true)
                .required(true),
            ),
        CreateCommand::new("offlinemode")
            .description("Mulai sesi playback hanya dari cache lokal")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "query",
                    "Nama lagu atau artis di cache lokal",
                )
                .required(true),
            ),
        CreateCommand::new("normalmode").description("Paksa kembali ke mode playback normal"),
        CreateCommand::new("skip").description("Lewati lagu saat ini"),
        CreateCommand::new("previous").description("Putar kembali lagu sebelumnya"),
        CreateCommand::new("pause").description("Jeda playback musik"),
        CreateCommand::new("resume").description("Lanjutkan playback musik"),
        CreateCommand::new("stop").description("Hentikan playback"),
        CreateCommand::new("replay").description("Putar ulang lagu saat ini dari awal"),
        CreateCommand::new("seek")
            .description("Pindah posisi playback")
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "seconds", "Posisi detik")
                    .required(true),
            ),
        CreateCommand::new("skipto")
            .description("Lompat ke lagu tertentu di antrean")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "position",
                    "Nomor urut lagu tujuan di antrean",
                )
                .required(true)
                .min_int_value(1),
            ),
        CreateCommand::new("queue").description("Lihat antrean lagu"),
        CreateCommand::new("clear").description("Kosongkan antrean lagu"),
        CreateCommand::new("remove")
            .description("Hapus lagu dari antrean")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "position",
                    "Nomor urut lagu di antrean",
                )
                .required(true)
                .min_int_value(1),
            ),
        CreateCommand::new("history").description("Lihat riwayat lagu yang baru diputar"),
        CreateCommand::new("nowplaying")
            .description("Tampilkan informasi lagu yang sedang diputar"),
        CreateCommand::new("loop")
            .description("Atur mode loop")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "mode", "Mode loop")
                    .required(true)
                    .add_string_choice("off", "off")
                    .add_string_choice("track", "track")
                    .add_string_choice("queue", "queue"),
            ),
        CreateCommand::new("shuffle").description("Acak queue"),
        CreateCommand::new("autoplay").description("Toggle autoplay"),
        CreateCommand::new("help").description("Lihat bantuan command"),
        CreateCommand::new("move")
            .description("Pindahkan posisi queue")
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "from", "Posisi asal")
                    .required(true),
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "to", "Posisi tujuan")
                    .required(true),
            ),
        CreateCommand::new("status").description("Status player"),
        CreateCommand::new("lyrics").description("Ambil lirik lagu aktif"),
        CreateCommand::new("cache-stats").description("Lihat jumlah lagu dan ukuran cache"),
        CreateCommand::new("cache-list")
            .description("Lihat daftar lagu di cache")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "query",
                    "Filter judul cache",
                )
                .required(false),
            ),
        CreateCommand::new("cache-delete")
            .description("Hapus lagu dari cache")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "query",
                    "Judul lagu cache yang akan dihapus",
                )
                .required(true),
            ),
        CreateCommand::new("sleep")
            .description("Set sleep timer")
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "minutes", "Jumlah menit")
                    .required(true),
            ),
        CreateCommand::new("reconnect").description("Sambung ulang voice connection"),
        CreateCommand::new("247")
            .description("Toggle mode 24/7 (bot tetap di voice tanpa idle timeout)"),
        CreateCommand::new("djrole")
            .description("Atur role DJ untuk kontrol playback (khusus Manage Server)")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "set",
                    "Tetapkan role DJ",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::Role,
                        "role",
                        "Role yang diizinkan mengontrol player",
                    )
                    .required(true),
                ),
            )
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "clear",
                "Hapus pembatasan role DJ",
            )),
        CreateCommand::new("playlist")
            .description("Kelola dan putar playlist pribadi Anda")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "create",
                    "Buat playlist kosong baru",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist (maks 50 karakter)",
                    )
                    .required(true),
                ),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "import",
                    "Salin playlist dari YouTube ke playlist baru",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist baru",
                    )
                    .required(true),
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "url",
                        "URL playlist YouTube",
                    )
                    .required(true),
                ),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "add",
                    "Tambah satu lagu ke playlist",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist tujuan",
                    )
                    .set_autocomplete(true)
                    .required(true),
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "query",
                        "Judul atau URL lagu",
                    )
                    .set_autocomplete(true)
                    .required(true),
                ),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "add-current",
                    "Tambah lagu yang sedang diputar ke playlist",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist tujuan (opsional, ada dropdown)",
                    )
                    .set_autocomplete(true)
                    .required(false),
                ),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "play",
                    "Putar seluruh lagu dari playlist ke antrean bot",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist (opsional, ada dropdown)",
                    )
                    .set_autocomplete(true)
                    .required(false),
                ),
            )
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "list",
                "Lihat semua playlist milik Anda di server ini",
            ))
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "view",
                    "Lihat daftar lagu di dalam playlist",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist (opsional, ada dropdown)",
                    )
                    .set_autocomplete(true)
                    .required(false),
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "page",
                        "Nomor halaman",
                    )
                    .required(false),
                ),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "remove",
                    "Hapus lagu dari playlist berdasarkan nomor urut",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist (opsional, ada dropdown)",
                    )
                    .set_autocomplete(true)
                    .required(false),
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "position",
                        "Nomor urut lagu (opsional, ada dropdown)",
                    )
                    .required(false),
                ),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "delete",
                    "Hapus seluruh playlist",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Nama playlist (opsional, ada dropdown)",
                    )
                    .set_autocomplete(true)
                    .required(false),
                ),
            ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_count_and_names() {
        let cmds = build_commands();
        assert_eq!(cmds.len(), 31);
        let serialized: Vec<serde_json::Value> = cmds
            .into_iter()
            .map(|c| serde_json::to_value(c).unwrap())
            .collect();
        let names: Vec<&str> = serialized
            .iter()
            .filter_map(|v| v["name"].as_str())
            .collect();
        for expected in [
            "play",
            "offlinemode",
            "normalmode",
            "skip",
            "previous",
            "pause",
            "resume",
            "stop",
            "replay",
            "seek",
            "skipto",
            "queue",
            "clear",
            "remove",
            "history",
            "nowplaying",
            "loop",
            "shuffle",
            "autoplay",
            "help",
            "move",
            "status",
            "lyrics",
            "cache-stats",
            "cache-list",
            "cache-delete",
            "sleep",
            "reconnect",
            "247",
            "djrole",
            "playlist",
        ] {
            assert!(names.contains(&expected), "missing command {expected}");
        }
    }
}

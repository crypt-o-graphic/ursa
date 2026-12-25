//! `ursa`: an Ursa device on the command line. Each `--profile` directory is one device (its
//! iroh key, and, for this tool, the account root in `account.root`), so a script can play
//! several people and several devices on one machine.
//!
//! The account root sits in the profile in the clear: this is a test and admin tool. The apps
//! keep it under the OS's protection instead.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use ursa_client::{Device, Edit, NetConfig, Session, UploadMeta};
use ursa_core::account::{Account, KeyFile, recovery_phrase, root_from_phrase};
use ursa_core::albums::AlbumRole;
use ursa_core::crypto::AccountKey;

#[derive(Parser)]
#[command(name = "ursa", version, about = "Ursa on the command line")]
struct Cli {
    /// This device's directory.
    #[arg(long, env = "URSA_PROFILE", global = true, default_value = "./ursa-profile")]
    profile: PathBuf,
    /// iroh relays (comma-separated); empty: n0's public ones.
    #[arg(long, env = "URSA_RELAY_URLS", value_delimiter = ',', global = true)]
    relay: Vec<String>,
    #[arg(long, env = "URSA_RELAY_TOKEN", global = true, hide_env_values = true)]
    relay_token: Option<String>,
    /// pkarr relays for account lookup (comma-separated); empty: iroh's.
    #[arg(long, env = "URSA_PKARR_RELAYS", value_delimiter = ',', global = true)]
    pkarr: Vec<String>,
    /// This device's name, as other devices list it.
    #[arg(long, global = true, default_value = "ursa CLI")]
    device_name: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an account on this device. Prints its id; --key-file also writes a recovery file.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long, requires = "passphrase")]
        key_file: Option<PathBuf>,
        #[arg(long, env = "URSA_PASSPHRASE", hide_env_values = true)]
        passphrase: Option<String>,
        /// Also print the 24-word recovery phrase.
        #[arg(long)]
        show_phrase: bool,
    },
    /// Recover an account onto this device from a key file or a recovery phrase.
    Recover {
        #[arg(long, requires = "passphrase", conflicts_with = "phrase")]
        key_file: Option<PathBuf>,
        #[arg(long, env = "URSA_PASSPHRASE", hide_env_values = true)]
        passphrase: Option<String>,
        #[arg(long)]
        phrase: Option<String>,
    },
    /// The account, its devices, nodes and friends, and the pool as reachable now.
    Status,
    /// Claim a node with the `ursa-claim:` link it printed, as one of this account's home nodes.
    Claim {
        link: String,
        #[arg(long, default_value = "")]
        label: String,
    },
    /// Print this account's invite (`ursa-invite:`), for friends to add.
    Invite,
    /// Add a friend from their invite, and grant them space on this account's nodes.
    Befriend {
        invite: String,
        #[arg(long, default_value_t = 10)]
        quota_gb: u64,
    },
    /// Upload files; prints each one's file id.
    Upload {
        files: Vec<PathBuf>,
        /// Into this library folder (a path like `Photos/2024`, made if missing).
        #[arg(long)]
        dir: Option<String>,
    },
    /// Upload a folder and everything in it; prints the new folder's id.
    UploadFolder {
        path: PathBuf,
        /// Into this library folder (a path, made if missing); the root without it.
        #[arg(long)]
        dir: Option<String>,
    },
    /// Download a library folder (a path) and everything in it into OUT.
    GetFolder { path: String, out: PathBuf },
    /// The library as folders, as JSON.
    Tree,
    /// Make a library folder and any missing above it (a path like `Photos/2024`).
    Mkdir { path: String },
    /// Move and/or rename a file or folder: SOURCE and DEST are library paths. A DEST that is a
    /// folder takes SOURCE inside it; otherwise SOURCE goes to DEST's folder under DEST's name.
    Mv { source: String, dest: String },
    /// Delete a file or a folder (and everything in it) by library path.
    Del { path: String },
    /// List the library: file id, size, name.
    Ls,
    /// Download a file.
    Get { file_id: String, out: PathBuf },
    /// Remove a file from the library.
    Rm { file_id: String },
    /// Rebuild missing shards onto live nodes.
    Repair,
    /// Offer a link code for a new device and wait for it. --yes confirms without asking.
    LinkOffer {
        #[arg(long)]
        yes: bool,
        /// Write the code to this file as well (for scripts).
        #[arg(long)]
        code_file: Option<PathBuf>,
    },
    /// Join an account with a link code from one of its devices.
    LinkJoin { code: String },
    /// Write a recovery key file for this account.
    ExportKey {
        path: PathBuf,
        #[arg(long, env = "URSA_PASSPHRASE", hide_env_values = true)]
        passphrase: String,
    },
    /// Republish the account's locator record.
    Publish,
    /// Make a share link to files and folders (library paths), for someone without Ursa.
    /// Prints the link.
    Share {
        #[arg(required = true)]
        paths: Vec<String>,
        /// What the link is called (default: from what it holds).
        #[arg(long, default_value = "")]
        name: String,
        /// How many days it lasts (at most 30).
        #[arg(long, default_value_t = 7.0)]
        days: f64,
        /// How many times it may be opened (default: until it expires).
        #[arg(long)]
        uses: Option<u32>,
        /// Ask for this passphrase when it is opened.
        #[arg(long, env = "URSA_SHARE_PASSPHRASE", hide_env_values = true)]
        passphrase: Option<String>,
        /// Never let an Ursa app download from the nodes themselves (which shows it this account's
        /// id and nodes): everything goes through the gateway.
        #[arg(long)]
        gateway_only: bool,
    },
    /// Open someone's share link. Alone, it lists what is in it; --out saves it to a folder, and
    /// --import copies it into this account's library. Opening spends one of the link's uses.
    Open {
        link: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        import: bool,
        /// With --import: into this library folder (a path, made if missing).
        #[arg(long, requires = "import")]
        dir: Option<String>,
        /// Only these files, by the number the list shows.
        #[arg(long, value_delimiter = ',')]
        only: Vec<u32>,
        #[arg(long, env = "URSA_SHARE_PASSPHRASE", hide_env_values = true)]
        passphrase: Option<String>,
    },
    /// Albums, this account's and shared ones. Alone, lists them: id, role, files, owner, name.
    Album {
        #[command(subcommand)]
        cmd: Option<AlbumCmd>,
    },
    /// List this account's share links: id, expiry, name, link.
    Shares,
    /// Stop a share link (by the id `shares` prints).
    Unshare { id: String },
    /// Show the share gateway new links use, or set it (`--reset`: the built-in one).
    Gateway {
        url: Option<String>,
        #[arg(long, conflicts_with = "url")]
        reset: bool,
    },
    /// Choose the code for this account's files: any K of N pieces rebuild a file. --auto
    /// goes back to picking it from the pool's size. Run `recode` to move existing files.
    Protection {
        #[arg(long, required_unless_present = "auto")]
        k: Option<u16>,
        #[arg(long, required_unless_present = "auto")]
        n: Option<u16>,
        #[arg(long, conflicts_with_all = ["k", "n"])]
        auto: bool,
    },
    /// Move every file to the chosen protection, deleting the old pieces.
    Recode,
    /// What the account stores, what each protection choice would let it store, the pool.
    Storage,
    /// Give friends this much space in total on your nodes, split equally.
    Give { gb: f64 },
    /// Delete pieces nothing references (left by stopped uploads and switches, deleted files,
    /// old indexes) that are older than the grace period.
    Gc {
        #[arg(long, default_value_t = 72.0)]
        grace_hours: f64,
    },
}

#[derive(Subcommand)]
enum AlbumCmd {
    /// Make an album of library files (by path); prints its id.
    New {
        name: String,
        paths: Vec<String>,
    },
    /// The files in an album, as JSON.
    Show {
        id: String,
    },
    /// Put library files in an album: your own, or one you may add to.
    Add {
        id: String,
        paths: Vec<String>,
    },
    /// Take your files out of an album (they stay in the library).
    Take {
        id: String,
        paths: Vec<String>,
    },
    Rename {
        id: String,
        name: String,
    },
    /// Delete an album. Its files stay in the library.
    Rm {
        id: String,
    },
    /// Set who is in your album (friends' account ids), replacing who was; nobody: stop sharing.
    Share {
        id: String,
        /// May add their own files.
        #[arg(long, value_delimiter = ',')]
        add: Vec<String>,
        /// May only look.
        #[arg(long, value_delimiter = ',')]
        view: Vec<String>,
    },
    /// Pick up what others changed, publish what you did, and list albums offered to you.
    Sync,
    /// Join an album offered to you.
    Join {
        id: String,
    },
    /// Leave an album, or turn an offer down.
    Leave {
        id: String,
    },
    /// Save an album's files to a folder.
    Get {
        id: String,
        out: PathBuf,
    },
    /// Copy other people's files from an album into your library, but for those it already has.
    Import {
        id: String,
        #[arg(long)]
        dir: Option<String>,
    },
    /// Make an invite link to your album, for someone who is not a friend; prints it. You let
    /// each person in (`requests` in `sync`, then `answer`), unless --auto.
    Invite {
        id: String,
        /// They may add their own files; otherwise only look.
        #[arg(long)]
        add: bool,
        /// How many days it lasts (at most 30).
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// How many people it lets in (default: until it expires).
        #[arg(long)]
        uses: Option<u32>,
        /// Let in whoever has the link without asking you.
        #[arg(long)]
        auto: bool,
    },
    /// List an album's invite links: id, who may do what, people let in, open or not, link.
    Invites {
        id: String,
    },
    /// Stop an invite link, by its id. Who is in the album stays in.
    Uninvite {
        link: String,
    },
    /// Let someone who asked in to your album, or turn them down.
    Answer {
        id: String,
        account: String,
        #[arg(long)]
        no: bool,
    },
    /// Ask to join an album, with the invite link someone sent you. They see your name, account
    /// id and nodes. Then `sync` until you are in.
    Ask {
        link: String,
    },
}

fn print_imported(done: &ursa_client::Imported) {
    for i in &done.items {
        println!("{}\t{}", i.file_id, i.name);
    }
    if done.already > 0 {
        eprintln!("{} already in your library", done.already);
    }
}

async fn album(s: &Session, cmd: &Option<AlbumCmd>) -> Result<()> {
    let files = async |paths: &[String]| -> Result<Vec<String>> {
        let mut out = Vec::new();
        for p in paths {
            match find(s, p).await?.with_context(|| format!("nothing at {p}"))? {
                Found::File(id) => out.push(id),
                Found::Folder(_) => bail!("{p} is a folder: albums hold files"),
            }
        }
        Ok(out)
    };
    let person = |role| move |a: &String| ursa_client::AlbumPerson { account: a.clone(), name: String::new(), role };
    match cmd {
        None => {
            for a in s.albums().await? {
                println!("{a}");
            }
        }
        Some(AlbumCmd::New { name, paths }) => println!("{}", s.create_album(name, &files(paths).await?).await?),
        Some(AlbumCmd::Show { id }) => println!("{}", serde_json::to_string_pretty(&s.open_album(id).await?)?),
        Some(AlbumCmd::Add { id, paths }) => s.add_to_album(id, &files(paths).await?).await?,
        Some(AlbumCmd::Take { id, paths }) => s.remove_from_album(id, &files(paths).await?).await?,
        Some(AlbumCmd::Rename { id, name }) => s.rename_album(id, name).await?,
        Some(AlbumCmd::Rm { id }) => s.delete_album(id).await?,
        Some(AlbumCmd::Share { id, add, view }) => {
            let people: Vec<_> = add
                .iter()
                .map(person(AlbumRole::Contributor))
                .chain(view.iter().map(person(AlbumRole::Viewer)))
                .collect();
            s.set_album_members(id, &people).await?;
        }
        Some(AlbumCmd::Sync) => println!("{}", serde_json::to_string_pretty(&s.sync_albums().await?)?),
        Some(AlbumCmd::Join { id }) => s.join_album(id).await?,
        Some(AlbumCmd::Leave { id }) => {
            s.sync_albums().await?;
            s.leave_album(id).await?;
        }
        Some(AlbumCmd::Get { id, out }) => {
            s.open_album(id).await?;
            for p in s.download_album(id, &[], out, |_, _| {}).await? {
                println!("{}", p.display());
            }
        }
        Some(AlbumCmd::Import { id, dir }) => {
            s.open_album(id).await?;
            let dir = match dir {
                Some(d) => s.make_folders(d).await?,
                None => None,
            };
            print_imported(&s.import_album(id, &[], dir, |_, _| {}).await?);
        }
        Some(AlbumCmd::Invite { id, add, days, uses, auto }) => {
            let opts = ursa_client::AlbumLinkOptions {
                role: if *add { AlbumRole::Contributor } else { AlbumRole::Viewer },
                expires_in_ms: i64::from(*days) * 24 * 60 * 60 * 1000,
                uses: *uses,
                approve: !auto,
            };
            println!("{}", s.create_album_link(id, opts).await?.link);
        }
        Some(AlbumCmd::Invites { id }) => {
            for l in s.album_links(id).await? {
                let role = if l.role == AlbumRole::Contributor { "add" } else { "look" };
                let open = if l.open { "open" } else { "closed" };
                println!("{}\t{role}\t{}\t{open}\t{}", l.id, l.joined, l.link);
            }
        }
        Some(AlbumCmd::Uninvite { link }) => s.stop_album_link(link).await?,
        Some(AlbumCmd::Answer { id, account, no }) => s.answer_album_request(id, account, !no).await?,
        Some(AlbumCmd::Ask { link }) => {
            let p = s.ask_for_album(link).await?;
            println!("{}\t{}\t{}", p.id, p.owner, p.name);
        }
    }
    Ok(())
}

/// What a library path names.
enum Found {
    /// `None`: the root.
    Folder(Option<String>),
    File(String),
}

impl Found {
    fn folder(self) -> Option<Option<String>> {
        match self {
            Found::Folder(f) => Some(f),
            Found::File(_) => None,
        }
    }
}

/// The folder or file at a `/`-separated library path (names compared ignoring case).
async fn find(s: &Session, path: &str) -> Result<Option<Found>> {
    let path = path.trim_matches('/');
    let tree = s.tree().await?;
    if path.is_empty() {
        return Ok(Some(Found::Folder(None)));
    }
    let lower = path.to_lowercase();
    if let Some(f) = tree.folders.iter().find(|f| f.path.to_lowercase() == lower) {
        return Ok(Some(Found::Folder(Some(f.id.clone()))));
    }
    let full =
        |i: &ursa_client::Item| if i.path.is_empty() { i.name.clone() } else { format!("{}/{}", i.path, i.name) };
    Ok(tree.files.iter().find(|i| full(i).to_lowercase() == lower).map(|i| Found::File(i.file_id.clone())))
}

fn root_path(profile: &Path) -> PathBuf {
    profile.join("account.root")
}

fn save_root(profile: &Path, root: &AccountKey) -> Result<()> {
    std::fs::create_dir_all(profile)?;
    std::fs::write(root_path(profile), ursa_core::account::recovery_phrase(root))?;
    Ok(())
}

fn load_root(profile: &Path) -> Result<AccountKey> {
    let phrase = std::fs::read_to_string(root_path(profile))
        .context("this profile has no account: create, recover or link-join first")?;
    root_from_phrase(&phrase).map_err(|e| anyhow!("{e}"))
}

/// Stack for the CLI's threads. Debug builds keep deep futures on the stack, and Windows gives a
/// process's main thread 1 MB: a claim overflowed it.
const STACK: usize = 16 << 20;

fn main() -> Result<()> {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(STACK)
                .enable_all()
                .build()?
                .block_on(async_main())
        })?
        .join()
        .map_err(|_| anyhow!("the CLI panicked"))?
}

async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let cli = Cli::parse();
    std::fs::create_dir_all(&cli.profile)?;
    let net = NetConfig { relays: cli.relay.clone(), relay_token: cli.relay_token.clone(), pkarr: cli.pkarr.clone() };
    let device = Device::start(&cli.profile, &net).await?;
    let platform = std::env::consts::OS;
    let result = run(&cli, &device, platform).await;
    device.shutdown().await;
    result
}

async fn session(cli: &Cli, device: &Arc<Device>, platform: &str) -> Result<Arc<Session>> {
    device.open(load_root(&cli.profile)?, &cli.device_name, platform).await
}

async fn run(cli: &Cli, device: &Arc<Device>, platform: &str) -> Result<()> {
    match &cli.cmd {
        Cmd::Create { name, key_file, passphrase, show_phrase } => {
            if root_path(&cli.profile).exists() {
                bail!("this profile already has an account");
            }
            let s = device.create_account(name, &cli.device_name, platform).await?;
            save_root(&cli.profile, s.account.root())?;
            if let (Some(path), Some(pass)) = (key_file, passphrase) {
                std::fs::write(path, KeyFile::create(&s.account, pass).map_err(|e| anyhow!("{e}"))?.to_json())?;
                eprintln!("wrote recovery key file {}", path.display());
            }
            if *show_phrase {
                eprintln!("recovery phrase: {}", recovery_phrase(s.account.root()));
            }
            println!("{}", s.account_id());
            eprintln!("account created; claim a node you own next (ursa claim <link>): the library needs one");
        }
        Cmd::Recover { key_file, passphrase, phrase } => {
            let account = match (key_file, phrase) {
                (Some(path), _) => KeyFile::from_json(&std::fs::read_to_string(path)?)
                    .and_then(|k| k.open(passphrase.as_deref().unwrap_or_default()))
                    .map_err(|e| anyhow!("{e}"))?,
                (None, Some(p)) => Account::from_root(root_from_phrase(p).map_err(|e| anyhow!("{e}"))?),
                (None, None) => bail!("give --key-file and --passphrase, or --phrase"),
            };
            let s = device.open(account.root().clone(), &cli.device_name, platform).await?;
            save_root(&cli.profile, s.account.root())?;
            let st = s.state().await;
            println!("{}", s.account_id());
            eprintln!(
                "recovered {:?}: {} device(s), {} home node(s), {} friend(s), head seq {:?}",
                st.name,
                st.devices.len(),
                st.home_nodes.len(),
                st.friends.len(),
                s.seq().await
            );
        }
        Cmd::Status => {
            let s = session(cli, device, platform).await?;
            let st = s.state().await;
            let out = serde_json::json!({
                "account": s.account_id(),
                "name": st.name,
                "device": device.id(),
                "seq": s.seq().await,
                "devices": st.devices,
                "home_nodes": st.home_nodes.iter().map(|n| &n.id).collect::<Vec<_>>(),
                "friends": st.friends.iter().map(|f| serde_json::json!({"account": f.account, "name": f.name})).collect::<Vec<_>>(),
                "pool": s.pool().await,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Cmd::Claim { link, label } => {
            let s = session(cli, device, platform).await?;
            let n = s.claim_node(link, label).await?;
            println!("{}", n.id);
        }
        Cmd::Invite => {
            let s = session(cli, device, platform).await?;
            println!("{}", s.invite().await.encode());
        }
        Cmd::Befriend { invite, quota_gb } => {
            let s = session(cli, device, platform).await?;
            let f = s.add_friend(invite, quota_gb * 1_000_000_000).await?;
            println!("{}", f.account);
        }
        Cmd::Upload { files, dir } => {
            let s = session(cli, device, platform).await?;
            let dir = match dir {
                Some(d) => s.make_folders(d).await?,
                None => None,
            };
            for f in files {
                let item =
                    s.upload(UploadMeta { path: f.clone(), dir: dir.clone(), ..Default::default() }, |_, _| {}).await?;
                println!("{}\t{}", item.file_id, item.name);
            }
        }
        Cmd::UploadFolder { path, dir } => {
            let s = session(cli, device, platform).await?;
            let dir = match dir {
                Some(d) => s.make_folders(d).await?,
                None => None,
            };
            let (id, n) = s.upload_folder(path, dir, |_, _| {}).await?;
            eprintln!("uploaded {n} file(s)");
            println!("{id}");
        }
        Cmd::GetFolder { path, out } => {
            let s = session(cli, device, platform).await?;
            let Some(Some(id)) = find(&s, path).await?.and_then(Found::folder) else { bail!("no folder at {path}") };
            let written = s.download_folder(&id, out, |_, _| {}).await?;
            println!("{}", written.display());
        }
        Cmd::Tree => {
            let s = session(cli, device, platform).await?;
            println!("{}", serde_json::to_string_pretty(&s.tree().await?)?);
        }
        Cmd::Mkdir { path } => {
            let s = session(cli, device, platform).await?;
            println!("{}", s.make_folders(path).await?.unwrap_or_default());
        }
        Cmd::Mv { source, dest } => {
            let s = session(cli, device, platform).await?;
            let src = find(&s, source).await?.with_context(|| format!("nothing at {source}"))?;
            // Into an existing folder, or to a new place and name.
            let (dir, name) = match find(&s, dest).await? {
                Some(Found::Folder(d)) => (d, None),
                Some(Found::File(_)) => bail!("{dest} is already there"),
                None => {
                    let d = dest.trim_matches('/');
                    let (parent, name) = d.rsplit_once('/').unwrap_or(("", d));
                    let dir = match find(&s, parent).await? {
                        Some(Found::Folder(d)) => d,
                        _ => bail!("no folder at {parent:?}"),
                    };
                    (dir, Some(name.to_string()))
                }
            };
            let mut edits = Vec::new();
            match src {
                Found::Folder(None) => bail!("the root can't move"),
                Found::Folder(Some(id)) => {
                    edits.push(Edit::MoveFolder { id: id.clone(), parent: dir });
                    if let Some(name) = name {
                        edits.push(Edit::RenameFolder { id, name });
                    }
                }
                Found::File(file_id) => {
                    edits.push(Edit::MoveFile { file_id: file_id.clone(), dir });
                    if let Some(name) = name {
                        edits.push(Edit::RenameFile { file_id, name });
                    }
                }
            }
            s.edit(edits).await?;
        }
        Cmd::Del { path } => {
            let s = session(cli, device, platform).await?;
            let edit = match find(&s, path).await?.with_context(|| format!("nothing at {path}"))? {
                Found::Folder(None) => bail!("the root can't be deleted"),
                Found::Folder(Some(id)) => Edit::DeleteFolder { id, only_folder: false },
                Found::File(file_id) => Edit::DeleteFile { file_id },
            };
            s.edit(vec![edit]).await?;
        }
        Cmd::Ls => {
            let s = session(cli, device, platform).await?;
            for i in s.list().await? {
                println!("{}\t{}\t{}", i.file_id, i.size, i.name);
            }
        }
        Cmd::Get { file_id, out } => {
            let s = session(cli, device, platform).await?;
            s.download(file_id, out, |_, _| {}).await?;
            eprintln!("wrote {}", out.display());
        }
        Cmd::Rm { file_id } => {
            let s = session(cli, device, platform).await?;
            s.delete(file_id).await?;
        }
        Cmd::Repair => {
            let s = session(cli, device, platform).await?;
            let r = s.repair(|_, _| {}).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            if !r.unrecoverable.is_empty() {
                bail!("{} object(s) could not be recovered", r.unrecoverable.len());
            }
        }
        Cmd::LinkOffer { yes, code_file } => {
            let s = session(cli, device, platform).await?;
            let (code, mut attempts) = s.offer_link().await;
            if let Some(p) = code_file {
                std::fs::write(p, code.to_string())?;
            }
            println!("{code}");
            eprintln!("waiting for a device to join…");
            while let Some((who, confirm, decide)) = attempts.recv().await {
                eprintln!("{} ({}) wants to join. Confirmation code: {confirm}", who.name, who.platform);
                let ok = if *yes {
                    true
                } else {
                    eprint!("Does the other device show {confirm}? [y/N] ");
                    std::io::stderr().flush().ok();
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line.trim().eq_ignore_ascii_case("y")
                };
                let _ = decide.send(ok);
                if ok {
                    // Give the reply time to reach the joiner, then record the device.
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    eprintln!("linked {}", who.name);
                    break;
                }
            }
        }
        Cmd::LinkJoin { code } => {
            if root_path(&cli.profile).exists() {
                bail!("this profile already has an account");
            }
            let linked = device
                .join(code, &cli.device_name, platform, |c| {
                    eprintln!("Confirmation code: {c} (check it matches the other device)")
                })
                .await?;
            save_root(&cli.profile, &linked.root)?;
            // The CLI takes its relays from its flags each run; say so when the other device's differ.
            if let Some(n) = &linked.network
                && !n.relays.is_empty()
            {
                eprintln!(
                    "The other device uses these relays (pass them with --relay next time): {}",
                    n.relays.join(", ")
                );
            }
            println!("{}", linked.session.account_id());
        }
        Cmd::ExportKey { path, passphrase } => {
            let account = Account::from_root(load_root(&cli.profile)?);
            std::fs::write(path, KeyFile::create(&account, passphrase).map_err(|e| anyhow!("{e}"))?.to_json())?;
            println!("{}", path.display());
        }
        Cmd::Protection { k, n, auto } => {
            let s = session(cli, device, platform).await?;
            let shape = if *auto { None } else { Some(ursa_client::storage::Shape { k: k.unwrap(), n: n.unwrap() }) };
            s.set_protection(shape).await?;
            println!("{}", serde_json::to_string(&s.storage(None).await?.protection)?);
        }
        Cmd::Recode => {
            let s = session(cli, device, platform).await?;
            let r = s.recode(|_, _| {}).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            if !r.failures.is_empty() {
                bail!("{} file(s) could not be re-coded", r.failures.len());
            }
        }
        Cmd::Storage => {
            let s = session(cli, device, platform).await?;
            println!("{}", serde_json::to_string_pretty(&s.storage(None).await?)?);
        }
        Cmd::Gc { grace_hours } => {
            let s = session(cli, device, platform).await?;
            let r = s.collect_garbage(std::time::Duration::from_secs_f64(grace_hours * 3600.0)).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
        }
        Cmd::Give { gb } => {
            let s = session(cli, device, platform).await?;
            s.set_give((gb * 1e9) as u64).await?;
        }
        Cmd::Publish => {
            let s = session(cli, device, platform).await?;
            println!("published to {} relay(s)", s.publish_locator().await?);
        }
        Cmd::Open { link, out, import, dir, only, passphrase } => {
            let s = session(cli, device, platform).await?;
            let info = match s.open_link(link, passphrase.as_deref()).await? {
                ursa_client::LinkOpened::Open(i) => i,
                ursa_client::LinkOpened::NeedsPassphrase => bail!("this link needs its passphrase (--passphrase)"),
            };
            eprintln!("{} ({} files, {} bytes)", info.name, info.files.len(), info.bytes);
            if let Some(out) = out {
                for p in s.download_link(&info.link_id, only, out, |_, _| {}).await? {
                    println!("{}", p.display());
                }
            }
            if *import {
                let dir = match dir {
                    Some(d) => s.make_folders(d).await?,
                    None => None,
                };
                print_imported(&s.import_link(&info.link_id, only, dir, |_, _| {}).await?);
            }
            if out.is_none() && !import {
                for f in &info.files {
                    let path = if f.dir.is_empty() { f.name.clone() } else { format!("{}/{}", f.dir, f.name) };
                    println!("{}\t{}\t{path}", f.index, f.size);
                }
            }
            let t = s.link_traffic(&info.link_id)?;
            eprintln!("pieces: {} from the nodes, {} through the gateway", t.direct_chunks, t.gateway_chunks);
        }
        Cmd::Share { paths, name, days, uses, passphrase, gateway_only } => {
            let s = session(cli, device, platform).await?;
            let mut opts = ursa_client::ShareOptions {
                name: name.clone(),
                expires_in_ms: (days * 24.0 * 3600.0 * 1000.0) as i64,
                uses: *uses,
                passphrase: passphrase.clone(),
                gateway_only: *gateway_only,
                ..Default::default()
            };
            for p in paths {
                match find(&s, p).await?.with_context(|| format!("nothing at {p}"))? {
                    Found::Folder(None) => bail!("share folders inside the library, not the whole of it"),
                    Found::Folder(Some(id)) => opts.folders.push(id),
                    Found::File(id) => opts.files.push(id),
                }
            }
            let link = s.share(opts).await?;
            eprintln!("{} ({} files), until {}", link.name, link.files, link.expires_ms);
            println!("{}", link.url);
        }
        Cmd::Album { cmd } => {
            let s = session(cli, device, platform).await?;
            album(&s, cmd).await?;
        }
        Cmd::Shares => {
            let s = session(cli, device, platform).await?;
            for l in s.shares().await {
                let state = if l.expired { "expired" } else { "live" };
                println!("{}	{}	{}	{}	{}", l.id, state, l.expires_ms, l.name, l.url);
            }
        }
        Cmd::Unshare { id } => {
            let s = session(cli, device, platform).await?;
            let r = s.stop_share(id).await?;
            println!(
                "stopped: gateway {}, {} home node(s), {} other node(s)",
                if r.gateway { "yes" } else { "unreachable" },
                r.home_nodes,
                r.nodes
            );
        }
        Cmd::Gateway { url, reset } => {
            let s = session(cli, device, platform).await?;
            if *reset {
                s.set_gateway(None).await?;
            } else if let Some(u) = url {
                s.set_gateway(Some(u)).await?;
            }
            println!("{}", s.gateway().await.unwrap_or_else(|| "(none)".into()));
        }
    }
    Ok(())
}

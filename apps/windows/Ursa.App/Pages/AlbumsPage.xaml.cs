using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Navigation;
using Ursa.App.Services;
using Windows.Storage;
using Windows.Storage.Pickers;
using Windows.System;

namespace Ursa.App.Pages;

/// <summary>
/// This account's albums and those friends share with it; click one to see everyone's files in
/// it. Files go in from Library and Files ("Add to album").
/// </summary>
public sealed partial class AlbumsPage : Page
{
    public Library Library => App.Library;
    private static Albums Albums => App.Library.Albums;

    /// <summary>The album being shown; null: the list of them.</summary>
    private Album? current;
    private List<AlbumFile> files = [];
    private bool loading;

    public AlbumsPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        Albums.Synced += OnSynced;
        await LoadAsync();
    }

    protected override void OnNavigatedFrom(NavigationEventArgs e) => Albums.Synced -= OnSynced;

    /// <summary>A check made on its own found what it found; leave a load or a selection alone.</summary>
    private async void OnSynced(AlbumSync sync)
    {
        ShowInvites(sync);
        if (!loading && Picked.Count == 0) await Guard("Couldn't load your albums", ShowAsync);
    }

    // ---------------------------------------------------------------------------------
    // Reading

    private async void OnRefresh(object sender, RoutedEventArgs e) => await LoadAsync();

    private async void OnRefreshAccelerator(KeyboardAccelerator sender, KeyboardAcceleratorInvokedEventArgs args)
    {
        args.Handled = true;
        await LoadAsync();
    }

    /// <summary>What this PC knows at once, then what others changed since.</summary>
    private async Task LoadAsync()
    {
        if (loading) return;
        loading = true;
        LoadingRing.IsActive = true;
        RefreshButton.IsEnabled = false;
        await Guard("Couldn't load your albums", async () =>
        {
            await ShowAsync();
            var sync = await Albums.SyncAsync();
            ShowInvites(sync);
            if (sync.Ended.Count > 0) Note($"No longer shared with you: {string.Join(", ", sync.Ended)}.");
            else if (sync.Problems.Count > 0) Note($"A shared album isn't up to date: {sync.Problems[0]}");
            await ShowAsync();
        });
        LoadingRing.IsActive = false;
        RefreshButton.IsEnabled = true;
        loading = false;
    }

    /// <summary>Shows the open album, or the list when it is gone or none is open.</summary>
    private async Task ShowAsync()
    {
        var all = await Albums.ListAsync();
        if (current is { } open) current = all.FirstOrDefault(a => a.Id == open.Id);
        bool inside = current is not null;
        Visibility list = inside ? Visibility.Collapsed : Visibility.Visible, album = inside ? Visibility.Visible : Visibility.Collapsed;
        AlbumList.Visibility = NewButton.Visibility = OpenLinkButton.Visibility = list;
        FileList.Visibility = BackButton.Visibility = DownloadButton.Visibility = MoreButton.Visibility = album;
        PeopleButton.Visibility = current is { Mine: true } ? Visibility.Visible : Visibility.Collapsed;
        CopyButton.Visibility = Visibility.Collapsed;

        if (current is not { } a)
        {
            HeaderTitle.Text = "Albums";
            HeaderSummary.Text = all.Count == 0 ? "" : $"{all.Count:N0} album{(all.Count == 1 ? "" : "s")}";
            // This account's own first, then the ones shared with it.
            AlbumList.ItemsSource = all.OrderBy(x => !x.Mine).ToList();
            Empty(all.Count == 0 && Invites.Children.Count == 0, "No albums yet",
                "An album gathers files without moving them, and can be shared with friends, or anyone you send an invite link: they see it in their Ursa, and can add to it if you let them.");
            _ = Albums.LoadCoversAsync(all);
            return;
        }

        var contents = await Albums.OpenAsync(a.Id);
        if (current?.Id != a.Id) return; // left it meanwhile
        var keep = new HashSet<string>(Picked.Select(f => f.Key));
        files = contents.Files;
        HeaderTitle.Text = a.Name;
        HeaderSummary.Text = contents.Album.Detail;
        FileList.ItemsSource = files;
        foreach (var f in files.Where(f => keep.Contains(f.Key))) FileList.SelectedItems.Add(f);
        DownloadButton.IsEnabled = files.Count > 0;
        CopyButton.Visibility = files.Any(f => f.FileId is null) ? Visibility.Visible : Visibility.Collapsed;
        LabelCopy();
        Empty(files.Count == 0, "Nothing in it yet",
            a.CanAdd ? "Select files in Library or Files and choose Add to album." : $"Files {a.Owner} adds show here.");
        if (contents.Missing.Count > 0) Note($"Couldn't reach {string.Join(", ", contents.Missing)}: what they added isn't shown.");
        _ = Albums.LoadThumbnailsAsync(a.Id, files);
    }

    private void Empty(bool show, string title, string body)
    {
        EmptyState.Visibility = show ? Visibility.Visible : Visibility.Collapsed;
        EmptyTitle.Text = title;
        EmptyBody.Text = body;
    }

    private void Note(string text)
    {
        NoteBar.Message = text;
        NoteBar.IsOpen = true;
    }

    /// <summary>Runs an action and turns a failure into the page's error bar.</summary>
    private async Task Guard(string failed, Func<Task> action)
    {
        try
        {
            ErrorBar.IsOpen = false;
            await action();
        }
        catch (Exception ex)
        {
            ErrorBar.Title = failed;
            ErrorBar.Message = ex.Message;
            ErrorBar.IsOpen = true;
        }
    }

    /// <summary>A change to albums, then the page as it is after it.</summary>
    private Task Change(string failed, Func<Task> action) => Guard(failed, async () =>
    {
        try { await action(); }
        finally { await ShowAsync(); }
    });

    /// <summary>Who asks to join, what is offered, and what this account waits for.</summary>
    private void ShowInvites(AlbumSync sync)
    {
        Invites.Children.Clear();
        foreach (var r in sync.Requests)
            Ask($"{r.Name} asks to join “{r.AlbumName}”",
                $"With your invite link: they could look{(r.Role == "contributor" ? ", and add their own files" : " and save files")}. They chose that name themselves. Account {r.Account[..10]}…",
                "Couldn't answer the request", ("Let in", () => Albums.AnswerAsync(r, true)), ("Decline", () => Albums.AnswerAsync(r, false)));
        foreach (var i in sync.Invites)
            Ask($"{i.Owner} shared “{i.Name}” with you", i.Role == "contributor" ? "You can look, and add your own files." : "You can look and save files.",
                "Couldn't answer the invitation", ("Join", () => Albums.JoinAsync(i.Id)), ("Not now", () => Albums.LeaveAsync(i.Id)));
        foreach (var a in sync.Asked)
            Ask($"Waiting to join “{a.Name}”", $"{a.Owner}'s Ursa has to be open to let you in. It shows up here by itself.",
                "Couldn't stop waiting", null, ("Stop waiting", () => Albums.CancelAskAsync(a.Id)));
    }

    /// <summary>A bar with a yes (if there is one) and a no; it goes once either is done.</summary>
    private void Ask(string title, string message, string failed, (string Text, Func<Task> Run)? yes, (string Text, Func<Task> Run) no)
    {
        var buttons = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Margin = new Thickness(0, 0, 0, 12) };
        var bar = new InfoBar { IsOpen = true, IsClosable = false, Title = title, Message = message, Content = buttons };
        void Add(string text, Func<Task> run, bool accent)
        {
            var button = new Button { Content = text };
            if (accent) button.Style = (Style)Application.Current.Resources["AccentButtonStyle"];
            button.Click += async (_, _) =>
            {
                foreach (var b in buttons.Children.OfType<Button>()) b.IsEnabled = false;
                await Change(failed, async () =>
                {
                    await run();
                    Invites.Children.Remove(bar);
                });
                foreach (var b in buttons.Children.OfType<Button>()) b.IsEnabled = true;
            };
            buttons.Children.Add(button);
        }
        if (yes is { } y) Add(y.Text, y.Run, true);
        Add(no.Text, no.Run, false);
        Invites.Children.Add(bar);
    }

    // ---------------------------------------------------------------------------------
    // Moving between the list and an album

    private async void OnAlbumClick(object sender, ItemClickEventArgs e)
    {
        if (e.ClickedItem is not Album a) return;
        await OpenAsync(a);
    }

    private async Task OpenAsync(Album? album)
    {
        current = album;
        files = [];
        FileList.ItemsSource = null;
        NoteBar.IsOpen = false;
        LoadingRing.IsActive = true;
        await Guard("Couldn't open it", ShowAsync);
        LoadingRing.IsActive = false;
    }

    private async void OnBack(object sender, RoutedEventArgs e) => await OpenAsync(null);

    private async void OnBackAccelerator(KeyboardAccelerator sender, KeyboardAcceleratorInvokedEventArgs args)
    {
        if (current is null) return;
        args.Handled = true;
        await OpenAsync(null);
    }

    // ---------------------------------------------------------------------------------
    // Files

    private List<AlbumFile> Picked => FileList.SelectedItems.OfType<AlbumFile>().ToList();

    /// <summary>What the commands act on: the selected files, or all of them.</summary>
    private List<AlbumFile> Targets => Picked is { Count: > 0 } p ? p : files;

    private void OnSelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        int n = FileList.SelectedItems.Count;
        DownloadButton.Label = n > 0 ? $"Download {n}" : "Download";
        LabelCopy();
    }

    /// <summary>What "add to library" would add: the others' files among the selected ones, or all it is not known to have.</summary>
    private List<AlbumFile> ToCopy => Picked is { Count: > 0 } p ? [.. p.Where(f => f.FileId is null)] : [.. files.Where(f => !f.Have)];

    private void LabelCopy()
    {
        int n = ToCopy.Count;
        CopyButton.Label = Picked.Count > 0 ? "Add selected to library" : n > 0 ? $"Add all to library ({n:N0})" : "All in your library";
        CopyButton.IsEnabled = n > 0;
    }

    private async void OnFileDoubleTapped(object sender, DoubleTappedRoutedEventArgs e)
    {
        if (current is not { } a || (e.OriginalSource as FrameworkElement)?.DataContext is not AlbumFile f) return;
        await Guard($"Couldn't open {f.Item.Name}", async () =>
        {
            string path = await Albums.OriginalAsync(a.Id, f);
            await Launcher.LaunchFileAsync(await StorageFile.GetFileFromPathAsync(path));
        });
    }

    private async void OnDownload(object sender, RoutedEventArgs e)
    {
        if (current is not { } a || Targets is not { Count: > 0 } targets) return;
        await Guard("Couldn't download", async () =>
        {
            if (await PickFolderAsync() is not { } dir) return;
            var paths = await Albums.DownloadAsync(a.Id, targets, dir);
            Note($"Saved {paths.Count:N0} file{(paths.Count == 1 ? "" : "s")}.");
        });
    }

    internal static async Task<string?> PickFolderAsync()
    {
        var picker = new FolderPicker { SuggestedStartLocation = PickerLocationId.Downloads };
        picker.FileTypeFilter.Add("*");
        WinRT.Interop.InitializeWithWindow.Initialize(picker, App.Window!.Hwnd);
        return (await picker.PickSingleFolderAsync())?.Path;
    }

    private async void OnCopy(object sender, RoutedEventArgs e)
    {
        var theirs = ToCopy;
        if (current is not { } a || theirs.Count == 0) return;
        CopyButton.IsEnabled = false;
        await Guard("Couldn't add them", async () =>
        {
            Note(await Albums.ImportAsync(a.Id, theirs));
            await ShowAsync();
        });
        LabelCopy();
    }

    // ---------------------------------------------------------------------------------
    // Albums

    private async void OnOpenLink(object sender, RoutedEventArgs e) => await OpenAnyLinkAsync();

    private async Task OpenAnyLinkAsync()
    {
        await OpenLinkDialog.ShowAsync(XamlRoot);
        // It may have been an invite: show that it is waiting.
        await LoadAsync();
    }

    private async void OnNew(object sender, RoutedEventArgs e)
    {
        if (await AlbumDialogs.NameAsync(XamlRoot, "New album", "Create", "") is not { } name) return;
        await Change("Couldn't make the album", async () =>
        {
            string id = await Albums.CreateAsync(name, []);
            current = (await Albums.ListAsync()).FirstOrDefault(a => a.Id == id);
        });
    }

    private void OnMoreOpening(object? sender, object e)
    {
        MoreMenu.Items.Clear();
        if (current is not { } a) return;
        void Add(string text, Func<Task> run)
        {
            var item = new MenuFlyoutItem { Text = text };
            item.Click += async (_, _) => await run();
            MoreMenu.Items.Add(item);
        }
        var own = Picked.Where(f => f.FileId is not null).Select(f => f.FileId!).ToList();
        if (own.Count > 0) Add($"Remove {own.Count:N0} from album", () => Change("Couldn't remove them", () => Albums.RemoveAsync(a.Id, own)));
        if (a.Mine)
        {
            if (own.Count == 1 && Picked.Count == 1) Add("Use as cover", () => Change("Couldn't set the cover", () => Albums.SetCoverAsync(a.Id, own[0])));
            if (files.Any(f => f.FileId is not null))
                Add("Share link…", () => Guard("Couldn't share it", () => ShareDialog.ShowAsync(XamlRoot, [], [], a.Name, [a.Id])));
            Add("Rename…", async () =>
            {
                if (await AlbumDialogs.NameAsync(XamlRoot, "Rename album", "Rename", a.Name) is { } name)
                    await Change("Couldn't rename it", () => Albums.RenameAsync(a.Id, name));
            });
            Add("Delete album…", async () =>
            {
                if (await AlbumDialogs.ConfirmAsync(XamlRoot, $"Delete {a.Name}?",
                        a.Shared ? "It goes for everyone in it. Your files stay in your library." : "Its files stay in your library.", "Delete"))
                    await Change("Couldn't delete it", () => Albums.DeleteAsync(a.Id));
            });
        }
        else
        {
            Add("Leave album…", async () =>
            {
                if (await AlbumDialogs.ConfirmAsync(XamlRoot, $"Leave {a.Name}?", "What you added goes from the album and stays in your library.", "Leave"))
                    await Change("Couldn't leave it", () => Albums.LeaveAsync(a.Id));
            });
        }
    }

    private async void OnPeople(object sender, RoutedEventArgs e)
    {
        if (current is not { } a) return;
        if (await AlbumDialogs.PeopleAsync(XamlRoot, a) is not { } people) return;
        await Change("Couldn't share it", () => Albums.SetMembersAsync(a.Id, people, a.Members));
    }
}

using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ursa.App.Services;

namespace Ursa.App.Pages;

/// <summary>The questions albums ask: a name, who is in one, and which one to add files to.</summary>
internal static class AlbumDialogs
{
    /// <summary>Asks for an album's name; null when cancelled.</summary>
    public static async Task<string?> NameAsync(XamlRoot root, string title, string action, string name)
    {
        var box = new TextBox { Header = "Name", Text = name, MinWidth = 320 };
        var dialog = Dialog(root, title, box, action);
        dialog.IsPrimaryButtonEnabled = name.Trim().Length > 0;
        box.TextChanged += (_, _) => dialog.IsPrimaryButtonEnabled = box.Text.Trim().Length > 0;
        return await dialog.ShowAsync() == ContentDialogResult.Primary ? box.Text.Trim() : null;
    }

    public static async Task<bool> ConfirmAsync(XamlRoot root, string title, string text, string action)
    {
        var dialog = Dialog(root, title, new TextBlock { Text = text, TextWrapping = TextWrapping.Wrap }, action);
        dialog.DefaultButton = ContentDialogButton.Close;
        return await dialog.ShowAsync() == ContentDialogResult.Primary;
    }

    /// <summary>
    /// Who is in an album, friend or not, and whether they may look or add; and its invite
    /// links, which change at once. Null when nobody is to be changed.
    /// </summary>
    public static async Task<List<(string Account, string Role)>?> PeopleAsync(XamlRoot root, Album album)
    {
        var albums = App.Library.Albums;
        var links = new List<AlbumLink>();
        try { links = await albums.LinksAsync(album.Id); } catch { /* the people still show */ }

        // One dialog can be open at a time, so making a link closes this one and comes back.
        while (true)
        {
            var panel = new StackPanel { Spacing = 12, MinWidth = 400 };
            var friends = App.Library.Friends.ToList();
            var people = friends.Select(f => (f.Account, f.Title))
                .Concat(album.Members.Where(m => friends.All(f => f.Account != m.Account))
                    .Select(m => (m.Account, Title: $"{(m.Name.Length == 0 ? m.Account[..8] : m.Name)} (by invite)")))
                .ToList();
            string[] roles = ["", "viewer", "contributor"];
            var boxes = new List<(string Account, ComboBox Box)>();
            foreach (var (account, title) in people)
            {
                var box = new ComboBox { Header = title, HorizontalAlignment = HorizontalAlignment.Stretch, ItemsSource = new[] { "Not in it", "Can look", "Can add" } };
                box.SelectedIndex = Math.Max(0, Array.IndexOf(roles, album.Members.FirstOrDefault(m => m.Account == account)?.Role ?? ""));
                boxes.Add((account, box));
                panel.Children.Add(box);
            }
            if (people.Count == 0) panel.Children.Add(Caption("Nobody yet. Add a friend in Pool, or make an invite link for someone who isn't one."));
            panel.Children.Add(Caption("They see the original files, location included, and each other's names and nodes. Taking someone out stops them seeing the album; what they saved stays theirs."));

            panel.Children.Add(new TextBlock { Text = "Invite links", Style = (Style)Application.Current.Resources["BodyStrongTextBlockStyle"] });
            foreach (var link in links.ToList()) panel.Children.Add(LinkRow(albums, link, () => links.Remove(link)));
            if (links.Count == 0) panel.Children.Add(Caption("None yet. One lets someone who isn't your friend into this album."));

            var dialog = Dialog(root, $"Share {album.Name}", new ScrollViewer { Content = panel }, people.Count == 0 ? "" : "Save");
            dialog.SecondaryButtonText = "New invite link…";
            if (people.Count == 0) dialog.CloseButtonText = "Close";
            var answer = await dialog.ShowAsync();
            if (answer == ContentDialogResult.Secondary)
            {
                if (await NewLinkAsync(root, album) is { } made) links.Insert(0, made);
                continue;
            }
            if (answer != ContentDialogResult.Primary) return null;
            return boxes.Where(b => b.Box.SelectedIndex > 0).Select(b => (b.Account, roles[b.Box.SelectedIndex])).ToList();
        }
    }

    private static TextBlock Caption(string text) => new()
    {
        Text = text,
        Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
        Foreground = Ui.Secondary,
        TextWrapping = TextWrapping.Wrap,
    };

    private static StackPanel LinkRow(Albums albums, AlbumLink link, Action gone)
    {
        var text = Caption(link.Detail);
        var copy = new Button { Content = "Copy", Visibility = link.Open ? Visibility.Visible : Visibility.Collapsed };
        var stop = new Button { Content = link.Open ? "Stop" : "Remove" };
        var row = new StackPanel { Spacing = 4, Children = { text, new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { copy, stop } } } };
        copy.Click += (_, _) =>
        {
            ShareDialog.CopyText(link.Link);
            copy.Content = "Copied";
        };
        stop.Click += async (_, _) =>
        {
            stop.IsEnabled = false;
            try
            {
                await albums.StopLinkAsync(link.Id);
                gone();
                row.Visibility = Visibility.Collapsed;
            }
            catch (Exception ex)
            {
                text.Text = ex.Message;
                stop.IsEnabled = true;
            }
        };
        return row;
    }

    /// <summary>Makes an invite link and copies it; null when cancelled.</summary>
    private static async Task<AlbumLink?> NewLinkAsync(XamlRoot root, Album album)
    {
        ComboBox Choice(string header, int index, params string[] options) =>
            new() { Header = header, ItemsSource = options, SelectedIndex = index, HorizontalAlignment = HorizontalAlignment.Stretch };
        int[] days = [1, 7, 30];
        int?[] uses = [null, 1, 5, 10, 25];
        var role = Choice("They can", 0, "Look and save", "Look and add");
        var time = Choice("Works for", 1, "1 day", "7 days", "30 days");
        var many = Choice("Lets in", 0, "Anyone, until it expires", "1 person", "5 people", "10 people", "25 people");
        var approve = new ToggleSwitch { Header = "I approve each person", IsOn = true };
        var hint = Caption("");
        void Explain() => hint.Text = approve.IsOn
            ? "They need Ursa, but don't have to be your friend. You let each one in under Albums."
            : "Whoever has the link gets in, the next time your Ursa is open. They need Ursa, but don't have to be your friend.";
        Explain();
        approve.Toggled += (_, _) => Explain();
        var status = new InfoBar { Severity = InfoBarSeverity.Error, IsClosable = false, IsOpen = false };
        var dialog = Dialog(root, "New invite link", new StackPanel { Spacing = 12, MinWidth = 380, Children = { role, time, many, approve, hint, status } }, "Make and copy link");
        AlbumLink? made = null;
        dialog.PrimaryButtonClick += async (_, args) =>
        {
            var deferral = args.GetDeferral();
            dialog.IsPrimaryButtonEnabled = false;
            status.IsOpen = false;
            try
            {
                made = await App.Library.Albums.CreateLinkAsync(album.Id, role.SelectedIndex == 1 ? "contributor" : "viewer",
                    days[time.SelectedIndex], uses[many.SelectedIndex], approve.IsOn);
                ShareDialog.CopyText(made.Link);
            }
            catch (Exception ex)
            {
                args.Cancel = true;
                status.Message = ex.Message;
                status.IsOpen = true;
            }
            finally
            {
                dialog.IsPrimaryButtonEnabled = true;
                deferral.Complete();
            }
        };
        await dialog.ShowAsync();
        return made;
    }

    /// <summary>Puts library files in an album the person picks, or a new one.</summary>
    public static async Task AddAsync(XamlRoot root, IReadOnlyList<string> files)
    {
        if (files.Count == 0) return;
        var albums = App.Library.Albums;
        var into = (await albums.ListAsync()).Where(a => a.CanAdd).ToList();
        if (into.Count > 0)
        {
            var list = new ListView
            {
                ItemsSource = into.Select(a => a.Mine ? a.Name : $"{a.Name} (from {a.Owner})").ToList(),
                SelectedIndex = 0,
                MinWidth = 320,
                MaxHeight = 360,
            };
            var dialog = Dialog(root, $"Add {files.Count:N0} file{(files.Count == 1 ? "" : "s")} to", list, "Add");
            dialog.SecondaryButtonText = "New album…";
            var answer = await dialog.ShowAsync();
            if (answer == ContentDialogResult.None) return;
            if (answer == ContentDialogResult.Primary)
            {
                if (list.SelectedIndex >= 0) await albums.AddAsync(into[list.SelectedIndex].Id, files);
                return;
            }
        }
        if (await NameAsync(root, "New album", "Create", "") is { } name) await albums.CreateAsync(name, files);
    }

    private static ContentDialog Dialog(XamlRoot root, string title, object content, string action) => new()
    {
        XamlRoot = root,
        Title = title,
        Content = content,
        PrimaryButtonText = action,
        CloseButtonText = "Cancel",
        DefaultButton = ContentDialogButton.Primary,
    };
}

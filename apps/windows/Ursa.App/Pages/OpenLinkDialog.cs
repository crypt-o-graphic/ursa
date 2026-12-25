using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ursa.App.Services;

namespace Ursa.App.Pages;

/// <summary>
/// Opens a link someone sent. A share link: see what is in it, then save files to this PC or copy
/// them into the library. An album invite: see what it is to, then ask to join. One dialog: it stays open and shows a failure in place.
/// </summary>
internal static class OpenLinkDialog
{
    public static async Task ShowAsync(XamlRoot root)
    {
        var albums = App.Library.Albums;
        OpenedLink? link = null;
        InvitePeek? invite = null;

        var url = new TextBox { Header = "Link", PlaceholderText = "https://…/#… or ursa-album:…", IsSpellCheckEnabled = false, IsTextPredictionEnabled = false };
        var passphrase = new TextBox
        {
            Header = "Passphrase",
            PlaceholderText = "From whoever sent the link",
            IsSpellCheckEnabled = false,
            IsTextPredictionEnabled = false,
            Visibility = Visibility.Collapsed,
        };
        var hint = new TextBlock
        {
            Text = "A share link, or an invite to an album. Opening a share link counts as one open. Files come straight from the sender's nodes when the link allows it, and through its gateway otherwise.",
            Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
            Foreground = Ui.Secondary,
            TextWrapping = TextWrapping.Wrap,
        };
        var list = new ListView { SelectionMode = ListViewSelectionMode.Multiple, MaxHeight = 320, Visibility = Visibility.Collapsed };
        var working = new ProgressBar { IsIndeterminate = true, Visibility = Visibility.Collapsed };
        var status = new InfoBar { IsClosable = false, IsOpen = false };
        var dialog = new ContentDialog
        {
            XamlRoot = root,
            Title = "Open a link",
            Content = new StackPanel { Spacing = 12, MinWidth = 420, Children = { url, passphrase, list, hint, working, status } },
            PrimaryButtonText = "Open",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Primary,
        };

        List<LinkFile> Chosen() => link is null ? [] : [.. link.Files.Where((_, i) => list.SelectedItems.Contains(list.Items[i]))];

        void Say(InfoBarSeverity severity, string title, string message)
        {
            status.Severity = severity;
            status.Title = title;
            status.Message = message;
            status.IsOpen = true;
        }

        void ShowInvite(InvitePeek p)
        {
            invite = p;
            dialog.Title = p.Name;
            url.Visibility = passphrase.Visibility = Visibility.Collapsed;
            hint.Text = $"{p.Owner} invites you to this album. You can look{(p.Role == "contributor" ? ", and add your own files" : " and save files")}. " + p.Status switch
            {
                "open" => $"Joining tells {p.Owner} your name, account and nodes, and later the others in the album too. You don't become friends, and get no space on each other's nodes.",
                "asked" => $"You asked to join. The album shows up under Albums once {p.Owner}'s Ursa has let you in.",
                "expired" => $"This invite has expired. Ask {p.Owner} for a new one.",
                "yours" => "This is your own album.",
                _ => "You are already in it.",
            };
            dialog.PrimaryButtonText = p.Status == "open" ? "Ask to join" : "";
            if (p.Status != "open") dialog.CloseButtonText = "Close";
        }

        // Every button keeps the dialog open and works in place.
        async void Run(ContentDialogButtonClickEventArgs args, string failed, Func<Task> action)
        {
            args.Cancel = true;
            var deferral = args.GetDeferral();
            status.IsOpen = false;
            working.Visibility = Visibility.Visible;
            dialog.IsPrimaryButtonEnabled = dialog.IsSecondaryButtonEnabled = false;
            url.IsEnabled = passphrase.IsEnabled = list.IsEnabled = false;
            try { await action(); }
            catch (Exception ex) { Say(InfoBarSeverity.Error, failed, ex.Message); }
            finally
            {
                working.Visibility = Visibility.Collapsed;
                dialog.IsPrimaryButtonEnabled = dialog.IsSecondaryButtonEnabled = true;
                url.IsEnabled = passphrase.IsEnabled = list.IsEnabled = true;
                deferral.Complete();
            }
        }

        dialog.PrimaryButtonClick += (_, args) =>
        {
            if (invite is not null)
            {
                Run(args, "Couldn't ask to join", async () => ShowInvite(await albums.AskAsync(url.Text)));
                return;
            }
            if (link is null)
            {
                Run(args, "Couldn't open the link", async () =>
                {
                    if (string.IsNullOrWhiteSpace(url.Text)) return;
                    if (Services.Albums.IsInvite(url.Text))
                    {
                        ShowInvite(await albums.PeekAsync(url.Text));
                        return;
                    }
                    string? pass = passphrase.Text.Length == 0 ? null : passphrase.Text;
                    link = await albums.OpenLinkAsync(url.Text, pass);
                    if (link is null)
                    {
                        passphrase.Visibility = Visibility.Visible;
                        Say(InfoBarSeverity.Informational, "", "This link asks for a passphrase.");
                        return;
                    }
                    dialog.Title = link.Name;
                    hint.Text = $"{link.Files.Count:N0} file{(link.Files.Count == 1 ? "" : "s")} · {GalleryItem.FormatBytes(link.Bytes)}";
                    foreach (var f in link.Files) list.Items.Add(new ListViewItem { Content = f.Label });
                    list.SelectAll();
                    url.Visibility = passphrase.Visibility = Visibility.Collapsed;
                    list.Visibility = Visibility.Visible;
                    dialog.PrimaryButtonText = "Add to my library";
                    dialog.SecondaryButtonText = "Save to this PC…";
                    dialog.CloseButtonText = "Close";
                });
                return;
            }
            Run(args, "Couldn't add them", async () =>
            {
                var files = Chosen();
                if (files.Count == 0) return;
                Say(InfoBarSeverity.Success, "", await albums.ImportLinkAsync(link, files));
            });
        };
        dialog.SecondaryButtonClick += (_, args) => Run(args, "Couldn't save them", async () =>
        {
            var files = Chosen();
            if (link is null || files.Count == 0 || await AlbumsPage.PickFolderAsync() is not { } dir) return;
            var paths = await albums.DownloadLinkAsync(link, files, dir);
            Say(InfoBarSeverity.Success, "", $"Saved {paths.Count:N0} file{(paths.Count == 1 ? "" : "s")} to {dir}.");
        });

        await dialog.ShowAsync();
        if (link is not null) await albums.CloseLinkAsync(link.Id);
    }
}

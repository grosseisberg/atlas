# fish completion for atlas(1)
set -l first __fish_use_subcommand

complete -c atlas -n $first -f -a search -d 'Search the store'
complete -c atlas -n $first -f -a show -d 'Show the details and permissions of an app'
complete -c atlas -n $first -f -a install -d 'Install apps, package files or AppImages'
complete -c atlas -n $first -f -a remove -d 'Remove installed apps'
complete -c atlas -n $first -f -a update -d 'Update everything, or only the named apps'
complete -c atlas -n $first -f -a list -d 'List installed apps'
complete -c atlas -n $first -f -a run -d 'Open an installed app'
complete -c atlas -n $first -f -a discover -d 'Show picks and popular apps, or a category'
complete -c atlas -n $first -f -a clean -d 'Remove Flatpak runtimes nothing uses'
complete -c atlas -n $first -f -a appimage -d 'List AppImages, or set their update source and launch options'
complete -c atlas -n $first -f -a config -d 'Show or change the settings'
complete -c atlas -n $first -f -a help -d 'Show the help'
complete -c atlas -n $first -f -a version -d 'Show the version'
complete -c atlas -n $first -l version -d 'Show the version'
complete -c atlas -l help -s h -d 'Show the help'

complete -c atlas -n '__fish_seen_subcommand_from search show install remove update list run' -l flatpak -d 'Use only Flatpak'
complete -c atlas -n '__fish_seen_subcommand_from search show install remove update list run' -l snap -d 'Use only Snap'
complete -c atlas -n '__fish_seen_subcommand_from search show install remove update list run' -l apt -d 'Use only APT'
complete -c atlas -n '__fish_seen_subcommand_from search show install remove update list run' -l rpm -d 'Use only RPM'
complete -c atlas -n '__fish_seen_subcommand_from show remove update list run' -l appimage -d 'Use only AppImages'
complete -c atlas -n '__fish_seen_subcommand_from install remove clean' -s y -d 'Do not ask for confirmation'
complete -c atlas -n '__fish_seen_subcommand_from search discover' -s n -x -d 'Show at most this many results'
complete -c atlas -n '__fish_seen_subcommand_from update' -l check -d 'Only list updates, install nothing'
complete -c atlas -n '__fish_seen_subcommand_from remove' -l keep-file -d 'Keep the file of a removed AppImage'
complete -c atlas -n '__fish_seen_subcommand_from appimage' -l reset -d 'Go back to the default'

complete -c atlas -n '__fish_seen_subcommand_from update' -f -a system -d 'System updates'
complete -c atlas -n '__fish_seen_subcommand_from discover' -f -a 'office graphics audiovideo network development game education science system utility'
complete -c atlas -n '__fish_seen_subcommand_from appimage' -f -a 'source args env'
complete -c atlas -n '__fish_seen_subcommand_from config' -f -a "(command atlas config 2>/dev/null | string split -f1 ' ')"

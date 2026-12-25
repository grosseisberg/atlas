# bash completion for atlas(1)
_atlas() {
    local cur=${COMP_WORDS[COMP_CWORD]} prev=${COMP_WORDS[COMP_CWORD-1]}
    local commands="search show install remove update list run discover clean appimage config help version"
    local store="--flatpak --snap --apt --rpm"
    COMPREPLY=()
    if ((COMP_CWORD == 1)); then
        mapfile -t COMPREPLY < <(compgen -W "$commands --help --version" -- "$cur")
        # Files open the window.
        [[ $cur == */* ]] && compopt -o filenames && mapfile -t COMPREPLY < <(compgen -f -- "$cur")
        return
    fi
    local options="" words=""
    case ${COMP_WORDS[1]} in
        search) options="$store -n" ;;
        show) options="$store --appimage" ;;
        install)
            options="$store -y"
            compopt -o filenames
            ;;
        remove) options="$store --appimage --keep-file -y" ;;
        update)
            options="$store --appimage --check"
            words="system"
            ;;
        list) options="$store --appimage" ;;
        run) options="$store --appimage" ;;
        discover)
            options="-n"
            words="office graphics audiovideo network development game education science system utility"
            ;;
        clean) options="-y" ;;
        appimage)
            options="--reset"
            ((COMP_CWORD == 2)) && words="source args env"
            ;;
        config)
            ((COMP_CWORD == 2)) && words=$(atlas config 2>/dev/null | cut -d' ' -f1)
            ;;
        help) words=$commands ;;
    esac
    if [[ $prev == -n ]]; then
        return
    elif [[ $cur == -* ]]; then
        mapfile -t COMPREPLY < <(compgen -W "$options --help" -- "$cur")
    elif [[ ${COMP_WORDS[1]} == install ]]; then
        mapfile -t COMPREPLY < <(compgen -f -- "$cur")
    else
        mapfile -t COMPREPLY < <(compgen -W "$words" -- "$cur")
    fi
}
complete -F _atlas atlas

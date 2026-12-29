# SPDX-License-Identifier: MIT OR Apache-2.0
# Zsh plugin loading order: command-not-found, fzf, autosuggestions,
# and zsh-syntax-highlighting STRICTLY LAST.

if [[ -r /etc/zsh_command_not_found ]]; then
    source /etc/zsh_command_not_found
fi

if [[ -r /usr/share/doc/fzf/examples/key-bindings.zsh ]]; then
    source /usr/share/doc/fzf/examples/key-bindings.zsh
fi
if [[ -r /usr/share/doc/fzf/examples/completion.zsh ]]; then
    source /usr/share/doc/fzf/examples/completion.zsh
fi

if [[ -r /usr/share/zsh-autosuggestions/zsh-autosuggestions.zsh ]]; then
    ZSH_AUTOSUGGEST_HIGHLIGHT_STYLE="fg=#858585"
    source /usr/share/zsh-autosuggestions/zsh-autosuggestions.zsh
fi

# Syntax highlighting colors tuned for VS Code Dark+.
if [[ -r /usr/share/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh ]]; then
    typeset -A ZSH_HIGHLIGHT_STYLES
    ZSH_HIGHLIGHT_STYLES[command]="fg=#4EC9B0"
    ZSH_HIGHLIGHT_STYLES[builtin]="fg=#569CD6"
    ZSH_HIGHLIGHT_STYLES[alias]="fg=#4EC9B0"
    ZSH_HIGHLIGHT_STYLES[function]="fg=#DCDCAA"
    ZSH_HIGHLIGHT_STYLES[unknown-token]="fg=#F44747,bold"
    ZSH_HIGHLIGHT_STYLES[path]="fg=#9CDCFE,underline"
    ZSH_HIGHLIGHT_STYLES[single-quoted-argument]="fg=#CE9178"
    ZSH_HIGHLIGHT_STYLES[double-quoted-argument]="fg=#CE9178"
    ZSH_HIGHLIGHT_STYLES[comment]="fg=#6A9955"
    source /usr/share/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh
fi

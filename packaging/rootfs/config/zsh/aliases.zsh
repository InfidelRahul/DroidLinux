# SPDX-License-Identifier: MIT OR Apache-2.0
# Developer aliases (only enabled in interactive Zsh sessions).

if command -v eza >/dev/null 2>&1; then
    alias ll='eza -lah --group-directories-first'
    alias la='eza -a'
    alias ls='eza --group-directories-first'
else
    alias ll='ls -lah --color=auto --group-directories-first'
    alias la='ls -A --color=auto'
    alias ls='ls --color=auto --group-directories-first'
fi

if command -v bat >/dev/null 2>&1; then
    alias cat='bat --paging=never'
elif command -v batcat >/dev/null 2>&1; then
    alias cat='batcat --paging=never'
    alias bat='batcat'
fi

alias update='sudo apt update && sudo apt upgrade'
alias cls='clear'
alias ..='cd ..'
alias ...='cd ../..'

alias gs='git status'
alias ga='git add'
alias gc='git commit'
alias gp='git push'
alias gl='git log --oneline --graph --decorate'

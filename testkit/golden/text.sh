#!/bin/sh
# The golden terminal's content: plain, bold and coloured text, then nothing.
printf 'post-wayland golden image\n\n'
printf '\033[1mbold\033[0m  \033[31mred\033[0m  \033[32mgreen\033[0m  \033[34mblue\033[0m\n'
printf 'The quick brown fox jumps over the lazy dog. 0123456789\n'
exec sleep 600

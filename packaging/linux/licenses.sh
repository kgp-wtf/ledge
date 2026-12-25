#!/bin/bash
# Run in the project on Linux: prints the notices of all crates that end up in
# Ledge for Linux, each text once. The result is licenses/linux.txt.
echo "Ledge for Linux contains these projects, used under the licences below."
echo "Where a project offers a choice, Ledge uses the MIT licence if there is one."
declare -A names
declare -a order
while read -r name version; do
    dir=$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$name-$version" 2>/dev/null | head -1)
    file=$(ls "$dir"/{LICENSE-MIT*,LICENSE_MIT*,license-mit*,LICENSE.MIT*,LICENSES/MIT*,LICENSE*,license*,LICENCE*,COPYING*} 2>/dev/null | head -1)
    key="${file:+$(tr -s ' \r\n\t' ' ' < "$file" | sha256sum | cut -c1-64)}"
    key=${key:-none}
    [ -n "${names[$key]}" ] || order+=("$key|$file")
    names[$key]+="${names[$key]:+, }$name $version"
done < <(cargo tree --locked -e normal --prefix none --format '{p}' | grep -v '(proc-macro)\|^ledge ' | awk '{print $1, substr($2, 2)}' | sort -u)
for entry in "${order[@]}"; do
    echo; echo "------------------------------------------------------------------------"
    echo "${names[${entry%%|*}]}" | fold -s -w 72; echo
    [ -n "${entry#*|}" ] && tr -d '\r' < "${entry#*|}" || echo "$(grep -hE "^(license|repository) = " "$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$(echo "${names[none]}" | cut -d, -f1 | tr " " -)")/Cargo.toml")"
done

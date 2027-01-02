# nothing made in a confine block runs after it with its caller's wider table: a function value is refused, a `fn` ends with
# the block; a `defer` runs within it, and a function made outside runs inside under the block's table
--- script
f = confine { "/home": "r" } do ok (@ do show-table end) end
fn keep do echo honest end
confine { "/home": "r" } do
    fn keep do echo mine end
    fn later do show-table end
    g = @ do echo ran end
    keep
    call $g
    defer do echo deferred end
end
r1 = try do call $f end catch e do $e.message end
print $r1
r2 = try do confine { "/home": "r" } do call $f end end catch e do $e.message end
print $r2
keep
outer = @ do echo outer end
confine { "/home": "r" } do call $outer end
later
--- stdout
mine
ran
deferred
a function was made in a `confine` block that has ended
a function was made in a `confine` block that has ended
honest
outer
--- stderr
ish: later: not found
--- status
127

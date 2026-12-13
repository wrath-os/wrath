# A service with a guard, which does what the scenario tells it to in /srv/say.

def render(ctx: Context) -> None:
    ctx.unit("guarded.service", {
        "Unit": {"Description": "Guarded, " + ctx.read("guarded.word")},
        "Service": {"ExecStart": "/run/system/bin/sleep infinity"},
        "Install": {"WantedBy": "multi-user.target"},
    })
    for when in ["before", "after"]:
        ctx.command(
            "guarded " + when,
            run = "guarded/%s.sh" % when,
            uses = ["coreutils"],
            doc = "What runs %s a switch." % when,
        )
    ctx.guard(["guarded.service"], before = "guarded before", after = "guarded after")

module(
    name = "guarded",
    options = {"guarded.word": option(types.str, default = "one", doc = "Anything.")},
    render = render,
)

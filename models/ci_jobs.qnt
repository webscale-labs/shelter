// -*- mode: Bluespec; -*-
/**
 * The rules of the CI job queue that must hold in every order of events, as docs/operations.md has them
 * ("Sandbox CI", "Stopping and restarting").
 *
 *  R1  A runner starts a job once the server knows that it has it. If either stops before that, the
 *      job goes back to the queue, also an effect, and it was no start. After `CLAIMS` such leases in a
 *      row it ends with an error, so that someone sees why it doesn't run.
 *  R2  A runner that gets no answer for the length of a lease stops its job. The lease then ends, and
 *      the job goes to another runner once, so it starts at most twice.
 *  R3  An effect never starts again by itself. If its runner is lost, it ends with an error.
 *  R4  A runner that is paused, stopped (its owner lost the right) or deleted gets no jobs, and nothing
 *      that it still sends counts, nor a result that the server could not store before. Its job goes to
 *      another runner as in R2.
 *  R5  A build of a push that such a runner had waits again however often it started.
 *  R6  Who takes a runner over gets a new token: the leases of the old one are void, and its jobs go back.
 *      An effect that started holds its bookmark until its lease would have ended.
 *  R7  A restart leaves remote jobs alone. A build or check of the server's own runner runs again, once.
 *      An effect on it ends with an error, unless the server was told to stop before the effect's
 *      closure went into its VM. Then the effect goes back to the queue, and it was no start.
 *  R8  A runner sends a result again until the server answers. The second one changes nothing.
 *  R9  While the database takes no writes, the server keeps a result that it got and stores it later. If
 *      it never fits, the job ends with an error. The lease can't end meanwhile.
 *  R10 The effects of a push are queued when its build passes. A newer push replaces those that wait,
 *      except with `noSupersede`. If one of the same commit still waits or runs, it stands for the newer
 *      push, too. A new run of the build queues no effect again.
 *  R11 A build that passes after the build of a newer push has no say about schedules, and queues only
 *      effects with `noSupersede`.
 *  R12 One effect of a bookmark runs at a time, and only on a runner that may have secrets.
 *  R13 Each use of a secret is a row of the audit log. If nobody says what an effect used, the log has the
 *      secrets that it was given. A report after its lease ended adds the uses, and nothing else.
 *  R14 When the last runner for a job is gone, checks and effects end with an error, and builds wait. A
 *      paused or stopped one may come back.
 *  R15 A push gets no build while every runner is paused or stopped. A maintainer can start the build of
 *      the newest push again, unless it waits or runs.
 *  R16 The jobs of a deleted project, and a deleted scratch run, stop: at once on the server's own runner,
 *      and on others with their next request, at the latest with the lease.
 *
 * The clock counts steps, and a lease lasts `LEASE` of them. Jobs have one system and one bookmark. The
 * order in which queued jobs start is left open. Uploads, caches, live output and the times of schedules
 * are not here, and neither is a manual retry of an effect, which is another job. There are only two pushes,
 * so these rules have only tests: after pushes of X, Y and X with `noSupersede`, X is deployed last again,
 * and a rerun of what trunk moved back to counts as the newest push. Hosted sites are not here either: only a
 * runner that may have secrets takes the build of trunk that makes a site, and such a build runs once more, with
 * new starts, if it passed without the site. So does the check of a proposal, if it passed without its preview.
 *
 * Each action takes its choices as parameters. `src/server/ci_model.rs` does the same to the server, for
 * traces of `driverStep` that `scripts/ci-traces.mjs` keeps in `ci_jobs.traces.json`.
 */
module ci_jobs {
  /// The time that a lease lasts without a heartbeat.
  pure val LEASE: int = 2
  /// How often a job other than an effect starts (R2).
  pure val STARTS: int = 2
  /// How often in a row a job is leased to runners that never say that they have it (R1).
  pure val CLAIMS: int = 5
  /// The last time of the clock.
  pure val LAST: int = 12
  /// The most leases of a trace.
  pure val LEASES: int = 8

  /// The server's own runner. Its jobs have no lease that ends.
  pure val SERVER: int = 0
  pure val REMOTE: Set[int] = Set(1, 2)
  pure val NOBODY: int = -1

  /// Job 1 is a check, 2 and 3 are the builds of the pushes 1 and 2, and 4 and 5 their effects.
  pure val JOBS: Set[int] = 1.to(5)
  pure val JOB_LIST: List[int] = [1, 2, 3, 4, 5]
  pure val PUSHES: Set[int] = Set(1, 2)

  pure def kindOf(j: int): str = if (j == 1) "check" else if (j <= 3) "build" else "effect"
  pure def buildOf(n: int): int = n + 1
  pure def effectOf(n: int): int = n + 3
  /// The push of a build or an effect.
  pure def pushOf(j: int): int = if (j <= 3) j - 1 else j - 3
  /// Whether the runner `r` may have secrets (R12).
  pure def trusted(r: int): bool = r != 2

  /// A row of the queue. `status` is `none` before the job is queued, and `gone` once it is deleted.
  /// `lease` is the lease under which it runs or ended, or 0. It ends at `until`, unless the server
  /// has the job's result in hand (`held`). `confirmed`: the server knows that the runner has the
  /// job. `starts` counts the leases for which it did, and `missed` those since then for which it did
  /// not. `log` is the lease that wrote the output. `push` is the newest push that an effect stands for.
  type Row = {
    status: str, runner: int, lease: int, until: int, confirmed: bool, held: bool, starts: int, missed: int,
    log: int, push: int,
  }

  /// What a runner does under a lease. `phase` is `sent` before the server answered its first
  /// heartbeat, or while the server itself prepares an effect, then `running`, and `ended` with the result `out`, which may arrive at any time and
  /// more than once. It is `gone` when nothing is left. The runner stops at `until`. `used`: the effect
  /// used a secret.
  type Work = { job: int, runner: int, phase: str, until: int, used: bool, out: str }

  /// What only the invariants read: how often each job started, ended, and was taken from a runner that
  /// may no longer have it, the result of its first end, the lease that gave it, when the job was
  /// deleted, the results that counted of runners that may not send any, and the pushes that passed with
  /// effects.
  type Ghost = {
    starts: int -> int, ends: int -> int, withdrawn: int -> int, result: int -> str, by: int -> int,
    deleted: int -> int, unwanted: int, wanted: Set[int],
  }

  /// `local`: the server runs jobs itself. `same`: both pushes are of the same commit. `keeps`: the effects
  /// have `noSupersede`. `rights` of a remote runner is `active`, `paused`, `stopped` or
  /// `gone`. `refusing`: the database takes no writes. `current` is the push whose evaluation decides
  /// about effects and schedules, or 0. `audit` has the effects whose uses of secrets are recorded, as
  /// `used` or as `unknown` (R13).
  /// `reaped`: the last step was one of the reaper.
  type State = {
    now: int, local: bool, same: bool, keeps: bool, rights: int -> str, refusing: bool, deleted: bool, pushes: int, current: int,
    rows: int -> Row, works: int -> Work, leases: int, audit: Set[(int, str)], reaped: bool, ghost: Ghost,
  }

  var s: State

  pure val NO_ROW: Row = {
    status: "none", runner: NOBODY, lease: 0, until: 0, confirmed: false, held: false, starts: 0,
    missed: 0, log: 0, push: 0,
  }
  pure val NO_WORK: Work = { job: 0, runner: NOBODY, phase: "gone", until: 0, used: false, out: "" }

  pure def isOver(status: str): bool = Set("passed", "failed", "error", "superseded").contains(status)
  pure def works(w: Work): bool = w.phase == "sent" or w.phase == "running"
  pure def setRow(t: State, j: int, row: Row): State = { ...t, rows: t.rows.set(j, row) }
  pure def setWork(t: State, l: int, w: Work): State = { ...t, works: t.works.set(l, w) }

  /// Whether the job of the lease `l` still runs under it.
  pure def live(t: State, l: int): bool = {
    val row = t.rows.get(t.works.get(l).job)
    row.status == "running" and row.lease == l
  }

  /// Whether the runner `r` may have jobs (R4).
  pure def active(t: State, r: int): bool =
    if (r == SERVER) t.local else t.rights.get(r) == "active"

  /// Whether the runner `r` may start the job `j` now (R4, R12).
  pure def mayClaim(t: State, r: int, j: int): bool = and {
    active(t, r),
    t.rows.get(j).status == "queued",
    kindOf(j) == "effect" implies
      (trusted(r) and PUSHES.forall(n => t.rows.get(effectOf(n)).status != "running")),
  }

  /// Whether some runner takes builds now (R15).
  pure def takesBuilds(t: State): bool = t.local or REMOTE.exists(r => active(t, r))

  /// Whether no runner is left that could ever take the job `j` (R14).
  pure def abandoned(t: State, j: int): bool =
    not(t.local) and REMOTE.forall(r =>
      t.rights.get(r) == "gone" or (kindOf(j) == "effect" and not(trusted(r))))

  // ---------------------------------------------------------------------------------------------
  // How a job ends or goes back to the queue.

  /// The job `j` ends as `status`.
  pure def endAs(t: State, j: int, status: str): State = {
    val g = t.ghost
    {
      ...setRow(t, j, { ...t.rows.get(j), status: status, held: false }),
      ghost: {
        ...g,
        ends: g.ends.set(j, g.ends.get(j) + 1),
        result: if (g.ends.get(j) == 0) g.result.set(j, status) else g.result,
      },
    }
  }

  pure def queue(t: State, j: int): State = setRow(t, j, { ...NO_ROW, status: "queued" })

  /// The audit log gets what the effect `j` used (R13).
  pure def record(t: State, j: int, what: str): State = { ...t, audit: t.audit.union(Set((j, what))) }

  /// Whether a newer push than that of the effect `row` has passed, which replaces it if it waits (R10).
  pure def replaced(t: State, row: Row): bool = row.push < t.current and not(t.keeps)

  /// The build of the push `n` passed. Its flake has effects if `effects` holds (R10, R11).
  pure def passed(t: State, n: int, effects: bool): State = {
    val t1 = [4, 5].foldl({ ...t, current: if (n < t.current) t.current else n }, (acc, j) => {
      val row = acc.rows.get(j)
      if (row.status == "queued" and replaced(acc, row)) endAs(acc, j, "superseded") else acc
    })
    if (not(effects) or (n < t.current and not(t.keeps))) t1
    else {
      val t2 = { ...t1, ghost: { ...t1.ghost, wanted: t1.ghost.wanted.union(Set(n)) } }
      val other = effectOf(3 - n)
      val row = t2.rows.get(other)
      if (Set("queued", "running").contains(row.status) and t2.same)
        setRow(t2, other, { ...row, push: if (row.push < n) n else row.push })
      else if (t2.rows.get(effectOf(n)).status != "none" or row.push == n) t2
      else setRow(t2, effectOf(n), { ...NO_ROW, status: "queued", push: n })
    }
  }

  /// The job `j` ends with the result `out` that the runner of the lease `l` sent.
  pure def accept(t: State, j: int, l: int, out: str): State = {
    val t1 = if (t.works.get(l).used) record(t, j, "used") else t
    val t2 = endAs(t1, j, if (out == "bare") "passed" else out)
    val t3 = { ...t2, ghost: { ...t2.ghost, by: t2.ghost.by.set(j, l) } }
    if (kindOf(j) == "build" and t3.rows.get(j).status == "passed") passed(t3, pushOf(j), out == "passed")
    else t3
  }

  /// The runner of the running job `j` lost it. `withdrawn`: because it may no longer have it, and not as
  /// it is gone. `told`: it said what it used.
  pure def lose(t: State, j: int, withdrawn: bool, told: bool): State = {
    val row = t.rows.get(j)
    val effect = kindOf(j) == "effect"
    val missed = if (row.confirmed or withdrawn) row.missed else row.missed + 1
    val again =
      if (not(row.confirmed)) missed < CLAIMS
      else not(effect) and (row.starts < STARTS or (withdrawn and kindOf(j) == "build"))
    val started = effect and row.confirmed
    val g = t.ghost
    val t1 = {
      ...if (started and not(told)) record(t, j, "unknown")
        else if (started and t.works.get(row.lease).used) record(t, j, "used")
        else t,
      ghost: { ...g, withdrawn: if (withdrawn) g.withdrawn.set(j, g.withdrawn.get(j) + 1) else g.withdrawn },
    }
    if (not(again)) endAs(setRow(t1, j, { ...row, missed: missed }), j, "error")
    else {
      val t2 = setRow(t1, j, {
        ...NO_ROW, status: "queued", starts: row.starts, missed: missed, push: row.push,
      })
      // It waits again.
      if (effect and replaced(t, row)) endAs(t2, j, "superseded") else t2
    }
  }

  /// The job `j` starts under the lease `l`.
  pure def start(t: State, j: int, l: int): State = {
    val g = t.ghost
    {
      ...setWork(t, l, { ...t.works.get(l), phase: "running" }),
      ghost: { ...g, starts: g.starts.set(j, g.starts.get(j) + 1) },
    }
  }

  /// The runner has to stop the job of `w`. If the server still waits for it, or it was an effect, the
  /// runner says so, and what it used (R13).
  pure def stopped(w: Work, awaited: bool): Work = {
    val says = awaited or (w.phase == "running" and kindOf(w.job) == "effect" and w.runner != SERVER)
    { ...w, phase: if (says) "ended" else "gone", out: "cancelled" }
  }

  /// The server's answer to the runner of the lease `l`, whose job is no longer its own.
  pure def stopWork(t: State, l: int): State = setWork(t, l, stopped(t.works.get(l), live(t, l)))

  // ---------------------------------------------------------------------------------------------
  // The steps as functions of the state.

  pure def doTick(t: State): State = {
    ...t,
    now: t.now + 1,
    // A runner that heard nothing stops in time (R2), and the server's own without its job (R16).
    works: t.works.keys().mapBy(l => {
      val w = t.works.get(l)
      val stops = if (w.runner == SERVER) not(live(t, l)) else works(w) and w.until <= t.now + 1
      if (stops) stopped(w, false) else w
    }),
  }

  pure def doPush(t: State): State = {
    val t1 = { ...t, pushes: t.pushes + 1 }
    if (takesBuilds(t)) queue(t1, buildOf(t1.pushes)) else t1
  }

  /// A job is leased to `r`. If its answer gets lost (`arrives`), the runner knows nothing of it.
  pure def doClaim(t: State, r: int, j: int, arrives: bool): State = {
    val l = t.leases + 1
    val own = r == SERVER
    val row = t.rows.get(j)
    val t1 = setRow({ ...t, leases: l }, j, {
      ...row, status: "running", runner: r, lease: l, until: t.now + LEASE, confirmed: own,
      starts: if (own) row.starts + 1 else row.starts, missed: if (own) 0 else row.missed,
    })
    val t2 = setWork(t1, l, {
      ...NO_WORK, job: j, runner: r, phase: if (arrives) "sent" else "gone", until: t.now + LEASE,
    })
    if (own and kindOf(j) != "effect") start(t2, j, l) else t2
  }

  /// The first heartbeat of a lease confirms it (R1). A lost answer leaves the runner as it was.
  pure def doHeartbeat(t: State, l: int, answered: bool): State = {
    val w = t.works.get(l)
    val row = t.rows.get(w.job)
    val kept = live(t, l) and row.until > t.now and active(t, w.runner)
    if (not(kept)) { if (answered) stopWork(t, l) else t }
    else {
      val t1 = setRow(t, w.job, {
        ...row, until: t.now + LEASE, confirmed: true, missed: 0,
        starts: if (row.confirmed) row.starts else row.starts + 1,
      })
      if (not(answered)) t1
      else {
        val t2 = setWork(t1, l, { ...w, until: t.now + LEASE })
        if (w.phase == "sent") start(t2, w.job, l) else t2
      }
    }
  }

  /// Output of the lease `l` arrives. It shows nothing if the job is no longer the runner's.
  pure def doProgress(t: State, l: int): State = {
    val w = t.works.get(l)
    if (live(t, l) and active(t, w.runner)) setRow(t, w.job, { ...t.rows.get(w.job), log: l })
    else if (works(w)) stopWork(t, l)
    else t
  }

  /// The server has the result `out` of the lease `l`, under which its job runs (R4).
  pure def take(t: State, l: int, out: str): State = {
    val w = t.works.get(l)
    val may = active(t, w.runner)
    val t1 = if (may) t else { ...t, ghost: { ...t.ghost, unwanted: t.ghost.unwanted + 1 } }
    if (out == "cancelled" or not(may)) lose(t, w.job, true, true) else accept(t1, w.job, l, out)
  }

  /// The result of the lease `l` arrives, perhaps late or again (R8, R9, R13).
  pure def doReport(t: State, l: int): State = {
    val w = t.works.get(l)
    val row = t.rows.get(w.job)
    val late = w.used and row.lease == l and isOver(row.status) and t.audit.contains((w.job, "unknown"))
    if (row.held) t
    else if (not(live(t, l))) { if (late and not(t.refusing)) record(t, w.job, "used") else t }
    else if (not(t.refusing)) take(t, l, w.out)
    else if (w.out == "cancelled" or not(active(t, w.runner))) t
    else setRow(t, w.job, { ...row, held: true })
  }

  /// One pass of the reaper: ends leases (R2, R3), and the jobs that nothing can take (R14).
  pure def doReap(t: State): State = JOB_LIST.foldl(t, (acc, j) => {
    val row = acc.rows.get(j)
    val over = row.status == "running" and row.runner != SERVER and row.until <= acc.now
    val t1 = if (over and not(row.held)) lose(acc, j, false, false) else acc
    val waits = t1.rows.get(j).status == "queued" and kindOf(j) != "build"
    if (waits and abandoned(t1, j)) endAs(t1, j, "error") else t1
  })

  /// The server ends without putting anything back, and starts again (R7).
  pure def doRestart(t: State): State = {
    val t1 = {
      ...t,
      works: t.works.keys().mapBy(l => {
        val w = t.works.get(l)
        if (w.runner == SERVER) { ...w, phase: "gone" } else w
      }),
    }
    JOB_LIST.foldl(t1, (acc, j) => {
      val row = acc.rows.get(j)
      if (row.status == "running" and row.runner == SERVER) lose(acc, j, false, false)
      // The output of a check is only in memory.
      else setRow(acc, j, { ...row, held: false, log: if (kindOf(j) == "check") 0 else row.log })
    })
  }

  /// The server is told to stop and starts again. Its effects that did not start go back to the queue (R7).
  pure def doStop(t: State): State = doRestart(JOB_LIST.foldl(t, (acc, j) => {
    val row = acc.rows.get(j)
    if (row.status != "running" or row.runner != SERVER or acc.works.get(row.lease).phase != "sent") acc
    else {
      val t1 = setRow(acc, j, { ...NO_ROW, status: "queued", starts: row.starts - 1, push: row.push })
      if (replaced(acc, row)) endAs(t1, j, "superseded") else t1
    }
  }))

  /// The leases of the runner's old token are void (R6). The old machine hears of it only later, and must
  /// not run an effect beside the next one (R12).
  pure def doTakeOver(t: State, r: int): State = {
    val right = if (t.rights.get(r) == "stopped") "active" else t.rights.get(r)
    JOB_LIST.foldl({ ...t, rights: t.rights.set(r, right) }, (acc, j) => {
      val row = acc.rows.get(j)
      if (row.status != "running" or row.runner != r) acc
      else if (kindOf(j) == "effect" and row.confirmed)
        setRow(acc, j, { ...row, lease: 0, held: false })
      else lose(acc, j, true, false)
    })
  }

  /// The row of the job `j` is deleted. Its runner hears of it with its next request (R16).
  pure def drop(t: State, j: int): State = {
    val row = t.rows.get(j)
    if (Set("none", "gone").contains(row.status)) t
    else {
      ...setRow(t, j, { ...row, status: "gone", held: false }),
      ghost: { ...t.ghost, deleted: t.ghost.deleted.set(j, t.now) },
    }
  }

  // ---------------------------------------------------------------------------------------------
  // The actions.

  action become(t: State): bool = s' = { ...t, reaped: false }

  /// Time passes.
  action tick: bool = all { s.now < LAST, become(doTick(s)) }

  /// Someone pushes to the default bookmark.
  action push: bool = all { s.pushes < 2, not(s.deleted), not(s.refusing), become(doPush(s)) }

  /// A maintainer starts the build of the newest push again, also one that passed (R15).
  action rerun(n: int): bool = all {
    n == s.pushes, not(s.refusing), takesBuilds(s),
    Set("none", "passed", "failed", "error").contains(s.rows.get(buildOf(n)).status), not(s.deleted),
    {
      val j = buildOf(n)
      val g = s.ghost
      become({
        ...queue(s, j),
        ghost: {
          ...g, starts: g.starts.set(j, 0), ends: g.ends.set(j, 0), withdrawn: g.withdrawn.set(j, 0),
          by: g.by.set(j, 0),
        },
      })
    },
  }

  /// The runner `r` asks for work and gets the job `j`.
  action claim(r: int, j: int, arrives: bool): bool = all {
    not(s.refusing), s.leases < LEASES, mayClaim(s, r, j), r == SERVER implies arrives,
    become(doClaim(s, r, j, arrives)),
  }

  action heartbeat(l: int, answered: bool): bool = all {
    works(s.works.get(l)), s.works.get(l).runner != SERVER, not(s.refusing),
    become(doHeartbeat(s, l, answered)),
  }

  /// The closure of the effect that the server prepared under the lease `l` goes into its VM.
  action enter(l: int): bool = all {
    s.works.get(l).phase == "sent", s.works.get(l).runner == SERVER, become(start(s, s.works.get(l).job, l)),
  }

  action progress(l: int): bool = all {
    s.works.get(l).phase == "running", not(s.refusing), become(doProgress(s, l)),
  }

  /// The effect of the lease `l` uses a secret.
  action useSecret(l: int): bool = all {
    s.works.get(l).phase == "running", kindOf(s.works.get(l).job) == "effect", not(s.works.get(l).used),
    become(setWork(s, l, { ...s.works.get(l), used: true })),
  }

  /// The job of the lease `l` ends on its runner with `out`: `passed`, `failed`, or `bare`, a build that
  /// passed and has no effects.
  action finish(l: int, out: str): bool = all {
    s.works.get(l).phase == "running", out == "bare" implies kindOf(s.works.get(l).job) == "build",
    become(setWork(s, l, { ...s.works.get(l), phase: "ended", out: out })),
  }

  action report(l: int): bool = all { s.works.get(l).phase == "ended", become(doReport(s, l)) }

  /// The database takes the result that the server has in hand, or only that there is none (R9).
  action store(j: int, whole: bool): bool = all {
    s.rows.get(j).held, not(s.refusing),
    {
      val l = s.rows.get(j).lease
      become(take(s, l, if (whole) s.works.get(l).out else "error"))
    },
  }

  action reap: bool = all { not(s.refusing), s' = { ...doReap(s), reaped: true } }
  action restart: bool = all { not(s.refusing), become(doRestart(s)) }
  action stop: bool = all { not(s.refusing), become(doStop(s)) }

  /// The database starts or stops to refuse writes.
  action refuse(refusing: bool): bool = all { s.refusing != refusing, become({ ...s, refusing: refusing }) }

  /// Someone pauses, resumes or deletes the runner `r`, or its owner loses or gets the right to have it.
  action setRights(r: int, right: str): bool = all {
    not(s.refusing), s.rights.get(r) != "gone", s.rights.get(r) != right,
    become({ ...s, rights: s.rights.set(r, right) }),
  }

  action takeOver(r: int): bool = all {
    not(s.refusing), s.rights.get(r) != "gone", become(doTakeOver(s, r)),
  }

  /// The machine of the runner `r` stops. What it sent before may still arrive.
  action die(r: int): bool = all {
    s.works.keys().exists(l => s.works.get(l).runner == r and works(s.works.get(l))),
    become({
      ...s,
      works: s.works.keys().mapBy(l => {
        val w = s.works.get(l)
        if (w.runner == r and works(w)) { ...w, phase: "gone" } else w
      }),
    }),
  }

  /// Someone deletes the check, as a scratch run can be.
  action cancel: bool = all {
    not(s.refusing), not(Set("none", "gone").contains(s.rows.get(1).status)), become(drop(s, 1)),
  }

  action deleteProject: bool = all {
    not(s.refusing), not(s.deleted), become({ ...JOB_LIST.foldl(s, (acc, j) => drop(acc, j)), deleted: true }),
  }

  pure def initial(local: bool): State = {
    now: 0, local: local, same: false, keeps: false, rights: REMOTE.mapBy(_ => "active"), refusing: false, deleted: false, pushes: 0,
    current: 0, rows: JOBS.mapBy(j => if (j == 1) { ...NO_ROW, status: "queued" } else NO_ROW),
    works: 1.to(LEASES).mapBy(_ => NO_WORK), leases: 0, audit: Set(), reaped: false,
    ghost: {
      starts: JOBS.mapBy(_ => 0), ends: JOBS.mapBy(_ => 0), withdrawn: JOBS.mapBy(_ => 0),
      result: JOBS.mapBy(_ => ""), by: JOBS.mapBy(_ => 0), deleted: JOBS.mapBy(_ => 0), unwanted: 0,
      wanted: Set(),
    },
  }

  /// The runner `r` takes the job `j` and starts it.
  pure def begin(t: State, r: int, j: int): State = {
    val t1 = doClaim(t, r, j, true)
    if (r != SERVER) doHeartbeat(t1, t1.leases, true)
    else if (kindOf(j) == "effect") start(t1, j, t1.leases)
    else t1
  }

  /// The build of the lease `l` passes.
  pure def pass(t: State, l: int): State =
    doReport(setWork(t, l, { ...t.works.get(l), phase: "ended", out: "passed" }), l)

  /// The effect of the first push waits, and so does the build of the second one.
  pure def effectWaits(t: State): State = doPush(pass(begin(doPush(t), 1, buildOf(1)), 1))

  /// The first effect runs, and that of the second push waits for it.
  pure def effectsMeet(t: State): State = pass(begin(begin(effectWaits(t), 1, effectOf(1)), 2, buildOf(2)), 3)

  /// A trace from the start seldom gets as far as the effects, so some start there.
  action init: bool = {
    nondet local = Set(true, false).oneOf()
    nondet same = Set(true, false).oneOf()
    nondet keeps = Set(true, false).oneOf()
    nondet from = 0.to(2).oneOf()
    val t = { ...initial(local), same: same, keeps: keeps }
    s' = if (from == 0) t else if (from == 1) effectWaits(t) else effectsMeet(t)
  }

  /// What the runners do.
  action work: bool = any {
    { nondet r = REMOTE.union(Set(SERVER)).oneOf()
      nondet j = JOBS.oneOf()
      nondet arrives = Set(true, false).oneOf()
      claim(r, j, arrives) },
    { nondet l = 1.to(s.leases).oneOf()
      nondet answered = Set(true, false).oneOf()
      heartbeat(l, answered) },
    { nondet l = 1.to(s.leases).oneOf()
      enter(l) },
    { nondet l = 1.to(s.leases).oneOf()
      progress(l) },
    { nondet l = 1.to(s.leases).oneOf()
      useSecret(l) },
    { nondet l = 1.to(s.leases).oneOf()
      nondet out = Set("passed", "bare", "failed").oneOf()
      finish(l, out) },
    { nondet l = 1.to(s.leases).oneOf()
      report(l) },
    { nondet j = JOBS.oneOf()
      nondet whole = Set(true, false).oneOf()
      store(j, whole) },
  }

  /// What else happens.
  action trouble: bool = any {
    { nondet n = PUSHES.oneOf()
      rerun(n) },
    restart, stop,
    { nondet refusing = Set(true, false).oneOf()
      refuse(refusing) },
    { nondet r = REMOTE.oneOf()
      nondet right = Set("active", "paused", "stopped", "gone").oneOf()
      setRights(r, right) },
    { nondet r = REMOTE.oneOf()
      takeOver(r) },
    { nondet r = REMOTE.oneOf()
      die(r) },
    { nondet rare = 0.to(3).oneOf()
      all { rare == 0, any { cancel, deleteProject } } },
  }

  action step: bool = any { tick, push, reap, work, trouble }

  // ---------------------------------------------------------------------------------------------
  // The traces that the server replays.

  /// Whether the server gives the job `j` to the runner `r` next: builds start first, then effects, then
  /// scratch runs, which the check is.
  def isNext(r: int, j: int): bool = {
    def rank(k) = if (k == 1) 9 else k
    mayClaim(s, r, j) and JOBS.forall(k => mayClaim(s, r, k) implies rank(j) <= rank(k))
  }

  /// Whether the server can do the same with the result of the lease `l` as [`doReport`].
  def canReport(l: int): bool = {
    val w = s.works.get(l)
    not(s.rows.get(w.job).held)
      and (s.refusing implies (live(s, l) and w.out != "cancelled" and active(s, w.runner)))
  }

  /// A result that the server has in hand.
  def holds: bool = JOBS.exists(j => s.rows.get(j).held)

  /// The runner `r` asks for work and gets none, although some waits.
  action idle(r: int): bool = all {
    not(s.refusing), s.rights.get(r) != "gone", JOBS.exists(j => s.rows.get(j).status == "queued"),
    JOBS.forall(j => not(mayClaim(s, r, j))), s' = s,
  }

  action driverInit: bool = {
    nondet local = Set(true, false).oneOf()
    nondet same = Set(true, false, false).oneOf()
    nondet keeps = Set(true, false, false).oneOf()
    s' = { ...initial(local), same: same, keeps: keeps }
  }

  /// Like `step`, but only what the replay can do: a result that never fits, a restart with a result in hand
  /// and a rerun have tests of their own.
  action driverWork: bool = any {
    { nondet r = 0.to(2).oneOf()
      nondet j = JOBS.oneOf()
      nondet arrives = Set(true, true, false).oneOf()
      all { isNext(r, j), claim(r, j, arrives) } },
    { nondet r = REMOTE.oneOf()
      idle(r) },
    { nondet l = 1.to(s.leases).filter(l => works(s.works.get(l))).oneOf()
      nondet answered = Set(true, false).oneOf()
      heartbeat(l, answered) },
    { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "sent").oneOf()
      enter(l) },
    { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "running").oneOf()
      all { s.works.get(l).runner != SERVER, progress(l) } },
    { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "running").oneOf()
      useSecret(l) },
    { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "running").oneOf()
      nondet out = Set("passed", "bare", "failed").oneOf()
      finish(l, out) },
    { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "ended").oneOf()
      all { canReport(l), report(l) } },
    { nondet j = JOBS.oneOf()
      store(j, true) },
  }

  /// The check, whose polls stay without an answer, for its end after `CLAIMS` of them.
  action missStep: bool = any {
    tick, reap,
    { nondet r = REMOTE.oneOf()
      nondet j = Set(1).oneOf()
      nondet arrives = Set(false).oneOf()
      claim(r, j, arrives) },
  }

  /// The effect of a push ends while the database takes no writes, and then its runner loses it.
  action heldStep: bool = any {
    all { not(holds), any {
      push,
      { nondet r = 0.to(2).oneOf()
        nondet j = JOBS.oneOf()
        nondet arrives = Set(true).oneOf()
        all { isNext(r, j), claim(r, j, arrives) } },
      { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "sent").oneOf()
        nondet answered = Set(true).oneOf()
        any { heartbeat(l, answered), enter(l) } },
      { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "running").oneOf()
        nondet out = Set("passed").oneOf()
        any { finish(l, out), useSecret(l) } },
      { nondet l = 1.to(s.leases).filter(l => s.works.get(l).phase == "ended").oneOf()
        all { canReport(l), kindOf(s.works.get(l).job) == "effect" implies s.refusing, report(l) } },
      { nondet refusing = Set(true, false).oneOf()
        val done = s.works.keys().exists(l =>
          s.works.get(l).phase == "ended" and kindOf(s.works.get(l).job) == "effect" and live(s, l))
        all { refusing == done, refuse(refusing) } },
    } },
    all { holds, any {
      tick, reap,
      { nondet refusing = Set(false).oneOf()
        refuse(refusing) },
      { nondet r = REMOTE.oneOf()
        nondet right = Set("active", "paused", "stopped", "gone").oneOf()
        any { setRights(r, right), takeOver(r) } },
      { nondet j = JOBS.oneOf()
        store(j, true) },
    } },
  }

  action driverStep: bool = any {
    driverWork, driverWork, driverWork, driverWork, push, tick,
    { nondet rare = 0.to(2).oneOf()
      all { rare == 0, any {
        all { not(holds), any { restart, stop } },
        { nondet refusing = Set(true, false).oneOf()
          refuse(refusing) },
        { nondet r = REMOTE.oneOf()
          nondet right = Set("active", "paused", "stopped", "gone").oneOf()
          setRights(r, right) },
        { nondet r = REMOTE.oneOf()
          takeOver(r) },
        { nondet r = REMOTE.oneOf()
          die(r) },
        { nondet rarer = 0.to(5).oneOf()
          all { rarer == 0, any { cancel, deleteProject } } },
      } } },
    reap,
  }

  // ---------------------------------------------------------------------------------------------
  // The invariants.

  /// A job ends at most once, and its result never changes (R8).
  val endsOnceInv = JOBS.forall(j => {
    val status = s.rows.get(j).status
    s.ghost.ends.get(j) <= 1
      and (isOver(status) iff (s.ghost.ends.get(j) == 1 and status != "gone"))
      and (isOver(status) implies status == s.ghost.result.get(j))
  })

  /// A result comes from the current lease, of a runner that may have the job (R4, R6, R8).
  val resultOfTheLeaseInv =
    s.ghost.unwanted == 0
      and JOBS.forall(j => s.ghost.by.get(j) == 0 or s.ghost.by.get(j) == s.rows.get(j).lease)

  /// An effect starts at most once (R3).
  val effectStartsOnceInv = PUSHES.forall(n => s.ghost.starts.get(effectOf(n)) <= 1)

  /// Other jobs start at most twice, apart from builds that were taken from their runners (R2, R5).
  val startsTwiceInv = JOBS.forall(j =>
    s.ghost.starts.get(j) <= STARTS + (if (kindOf(j) == "build") s.ghost.withdrawn.get(j) else 0))

  /// A job that no runner had started ends only after `CLAIMS` leases (R1).
  val unstartedGoesBackInv = JOBS.forall(j => {
    val row = s.rows.get(j)
    (row.status == "error" and row.runner != NOBODY) implies (row.confirmed or row.missed >= CLAIMS)
  })

  /// Once an effect is over, the uses of its secrets are recorded, and as unknown only if its result did
  /// not come in time (R13).
  val usesAreRecordedInv = and {
    s.works.keys().forall(l => {
      val w = s.works.get(l)
      (w.used and isOver(s.rows.get(w.job).status))
        implies Set("used", "unknown").exists(what => s.audit.contains((w.job, what)))
    }),
    PUSHES.forall(n => s.audit.contains((effectOf(n), "unknown")) implies s.ghost.by.get(effectOf(n)) == 0),
  }

  /// The evaluation of the newest push whose build passed is the current one (R11).
  val newestIsCurrentInv =
    PUSHES.forall(n => s.rows.get(buildOf(n)).status == "passed" implies n <= s.current)

  /// An effect that waits is of the current evaluation, except with `noSupersede`, and none comes before
  /// its build passed (R10).
  val waitingEffectIsCurrentInv = PUSHES.forall(n => {
    val effect = s.rows.get(effectOf(n))
    (effect.status == "queued" implies not(replaced(s, effect)))
      and (not(Set("none", "gone").contains(effect.status)) implies s.ghost.wanted.contains(n))
  })

  /// A push that passed last and has effects has one that nothing replaced (R10).
  val newestPushDeploysInv = (s.ghost.wanted.contains(s.current) and not(s.deleted)) implies
    PUSHES.exists(n => {
      val effect = s.rows.get(effectOf(n))
      effect.push == s.current and effect.status != "superseded"
    })

  /// A push deploys once, however often it was built (R10).
  val onePerPushInv = s.rows.get(4).push == 0 or s.rows.get(4).push != s.rows.get(5).push

  /// One effect runs at a time, on a runner that may have secrets (R12).
  val oneEffectAtATimeInv = {
    val effects = s.works.keys().filter(l =>
      s.works.get(l).phase == "running" and kindOf(s.works.get(l).job) == "effect")
    effects.size() <= 1 and effects.forall(l => trusted(s.works.get(l).runner))
  }

  /// After the reaper, a running job has a lease, a worker of this server, or a result in hand (R2, R9).
  val noStuckJobInv = s.reaped implies JOBS.forall(j => {
    val row = s.rows.get(j)
    row.status == "running" implies or {
      row.held,
      row.runner != SERVER and row.until > s.now,
      row.runner == SERVER and s.works.get(row.lease).phase != "gone",
    }
  })

  /// After the reaper, only builds wait for a runner that won't come (R14).
  val noAbandonedJobInv = s.reaped implies JOBS.forall(j =>
    (s.rows.get(j).status == "queued" and abandoned(s, j)) implies kindOf(j) == "build")

  /// What is deleted leaves nothing running (R16).
  val deletedStopsInv = and {
    s.deleted implies JOBS.forall(j => Set("none", "gone").contains(s.rows.get(j).status)),
    s.works.keys().forall(l => {
      val w = s.works.get(l)
      (works(w) and s.rows.get(w.job).status == "gone")
        implies s.now < s.ghost.deleted.get(w.job) + (if (w.runner == SERVER) 1 else LEASE)
    }),
  }

  /// The output of a job is that of its lease, not of an earlier one. A void lease has no number.
  val outputOfTheLeaseInv = JOBS.forall(j => {
    val row = s.rows.get(j)
    row.lease == 0 or Set(0, row.lease).contains(row.log)
  })

  // ---------------------------------------------------------------------------------------------
  // The witnesses: each state must be reached, so that no invariant holds as nothing happens.

  def some(j: int, status: str): bool = s.rows.get(j).status == status
  def aWork(holds: Work => bool): bool = s.works.keys().exists(l => holds(s.works.get(l)))

  val checkPassedWit = some(1, "passed")
  val checkFailedWit = some(1, "failed")
  val checkErrorWit = some(1, "error") and s.rows.get(1).starts == STARTS
  val buildWithdrawnWit = PUSHES.exists(n => s.ghost.starts.get(buildOf(n)) > STARTS)
  val effectPassedWit = some(4, "passed") and s.audit.contains((4, "used"))
  val effectFailedWit = some(4, "failed")
  val effectLostWit = some(4, "error") and s.rows.get(4).confirmed
  val effectSupersededWit = some(4, "superseded")
  val effectAbandonedWit = some(4, "error") and s.rows.get(4).runner == NOBODY
  val effectWentBackWit = some(4, "queued") and aWork(w => w.job == 4)
  val effectPutBackWit = some(4, "queued") and aWork(w => w.job == 4 and w.runner == SERVER)
  val oldBuildLateWit = some(2, "passed") and s.current == 2 and some(4, "none")
  val oldEffectStaysWit = some(4, "queued") and s.rows.get(4).push < s.current
  val standsForBothWit = s.rows.get(4).push == 2 and some(4, "passed")
  val bareBuildWit = some(2, "passed") and some(4, "none") and s.current == 1
  val lateResultWit = s.works.keys().exists(l =>
    s.works.get(l).phase == "ended" and s.works.get(l).out == "passed" and not(live(s, l))
      and s.rows.get(s.works.get(l).job).lease > l)
  val lateUsesWit = Set("used", "unknown").forall(what => s.audit.contains((4, what)))
  val heldWit = JOBS.exists(j => s.rows.get(j).held)
  val notWholeWit = JOBS.exists(j => some(j, "error") and s.ghost.by.get(j) > 0)
  val cancelledWit = aWork(w => w.out == "cancelled" and w.phase == "ended")
  val takenOverWit = JOBS.exists(j => some(j, "running") and s.rows.get(j).lease == 0)
  val unansweredWit = aWork(w => w.phase == "sent" and s.rows.get(w.job).confirmed)
  val deletedWhileRunningWit = s.deleted and aWork(works)
  val outputWit = JOBS.exists(j => s.rows.get(j).log > 0)

  // ---------------------------------------------------------------------------------------------
  // The runs: orders of events that a driver should always replay.

  action check(cond: bool): bool = all { cond, s' = s }

  /// Every lease ends, however far the clock is.
  action expire: bool =
    become(doReap({ ...s, rows: JOBS.mapBy(j => { ...s.rows.get(j), until: s.now }) }))

  /// The first push, and its effect waits.
  run firstPush =
    (s' = initial(false)).then(push).then(claim(1, 2, true)).then(heartbeat(1, true))
      .then(finish(1, "passed")).then(report(1))

  /// The answer to a poll gets lost, twice. The effect did not start, so it still runs (R1).
  run lostPollsTest =
    firstPush
      .then(claim(1, 4, false)).then(tick).then(tick).then(reap)
      .then(claim(1, 4, false)).then(tick).then(tick).then(reap)
      .then(claim(1, 4, true)).then(heartbeat(4, true)).then(finish(4, "passed"))
      .then(report(4)).then(report(4))
      .expect(some(4, "passed") and s.ghost.starts.get(4) == 1)

  /// Nobody confirms a job, again and again, and it ends (R1).
  run unconfirmedJobTest =
    (s' = initial(false)).then(CLAIMS.reps(_ => claim(1, 1, false).then(expire)))
      .expect(some(1, "error") and s.ghost.starts.get(1) == 0)

  /// The runner of an effect is cut off, and says later what it used (R13).
  run lateUsesTest =
    firstPush
      .then(claim(1, 4, true)).then(heartbeat(2, true)).then(useSecret(2)).then(tick).then(tick).then(reap)
      .then(check(some(4, "error") and s.audit == Set((4, "unknown")))).then(report(2)).then(report(2))
      .expect(some(4, "error") and s.audit == Set((4, "unknown"), (4, "used")))

  /// A runner dies in an effect that used a secret (R3, R13).
  run lostEffectTest =
    firstPush
      .then(claim(1, 4, true)).then(heartbeat(2, true)).then(useSecret(2)).then(die(1)).then(tick).then(tick)
      .then(reap)
      .expect(some(4, "error") and s.audit == Set((4, "unknown")))

  /// The same on the server's own runner, which stops (R7, R13).
  run restartEndsEffectTest =
    (s' = initial(true)).then(push).then(claim(0, 2, true)).then(finish(1, "passed")).then(report(1))
      .then(claim(0, 4, true)).then(enter(2)).then(useSecret(2)).then(restart)
      .expect(some(4, "error") and s.audit == Set((4, "unknown")))

  /// The server is told to stop while it prepares an effect, which starts after that (R7).
  run stopPutsEffectBackTest =
    (s' = initial(true)).then(push).then(claim(0, 2, true)).then(finish(1, "passed")).then(report(1))
      .then(claim(0, 4, true)).then(stop)
      .then(check(some(4, "queued") and s.rows.get(4).starts == 0 and s.audit == Set()))
      .then(claim(0, 4, true)).then(enter(3)).then(finish(3, "passed")).then(report(3))
      .expect(some(4, "passed") and s.ghost.starts.get(4) == 1)

  /// An effect whose poll was not answered goes back after a newer push passed, which replaces it (R10).
  run supersededWhileLeasedTest =
    firstPush
      .then(claim(1, 4, false)).then(push).then(claim(2, 3, true)).then(heartbeat(3, true))
      .then(finish(3, "passed")).then(report(3)).then(tick).then(tick).then(reap)
      .expect(some(4, "superseded") and some(5, "queued"))

  /// The newer push is of the same commit. The effect that nobody confirmed stands for it, and goes back.
  /// A new run of the build queues no other one (R10).
  run sameCommitTest =
    (s' = { ...initial(false), same: true }).then(push).then(claim(1, 2, true)).then(heartbeat(1, true))
      .then(finish(1, "passed")).then(report(1)).then(claim(1, 4, false)).then(push).then(claim(2, 3, true))
      .then(heartbeat(3, true)).then(finish(3, "passed")).then(report(3)).then(tick).then(tick).then(reap)
      .then(check(some(4, "queued") and some(5, "none"))).then(claim(1, 4, true)).then(heartbeat(4, true))
      .then(finish(4, "passed")).then(report(4)).then(rerun(2)).then(claim(2, 3, true))
      .then(heartbeat(5, true)).then(finish(5, "passed")).then(report(5))
      .expect(some(3, "passed") and some(4, "passed") and some(5, "none"))

  /// With `noSupersede` both effects run, whichever build passes last (R10, R11).
  run keptEffectsTest =
    (s' = { ...initial(false), keeps: true }).then(push).then(push).then(claim(1, 2, true))
      .then(heartbeat(1, true)).then(claim(2, 3, true)).then(heartbeat(2, true)).then(finish(2, "passed"))
      .then(report(2)).then(finish(1, "passed")).then(report(1))
      .expect(s.current == 2 and some(4, "queued") and some(5, "queued"))

  /// The build of an older push passes last, and the newer one has no effects (R11).
  run olderBuildLastTest =
    (s' = initial(false)).then(push).then(push).then(claim(1, 2, true)).then(heartbeat(1, true))
      .then(claim(2, 3, true)).then(heartbeat(2, true)).then(finish(2, "bare")).then(report(2))
      .then(finish(1, "passed")).then(report(1))
      .expect(s.current == 2 and some(2, "passed") and some(4, "none"))

  /// Someone takes a runner over that runs an effect. The next effect waits for the lease (R6, R12).
  run takeOverKeepsOneEffectTest =
    (s' = effectsMeet(initial(false))).then(takeOver(1)).then(reap)
      .then(check(some(4, "running") and some(5, "queued") and not(mayClaim(s, 1, 5))))
      .then(tick).then(tick).then(reap)
      .expect(some(4, "error") and mayClaim(s, 1, 5))

  /// The build of the first push starts, and its runner is paused.
  run pausedBuild(l: int): bool =
    claim(1, 2, true).then(heartbeat(l, true)).then(progress(l)).then(setRights(1, "paused"))
      .then(heartbeat(l, true)).then(report(l)).then(setRights(1, "active"))

  /// A build waits again however often it was taken from a runner (R4, R5).
  run pausedBuildTest =
    (s' = initial(false)).then(push).then(pausedBuild(1)).then(pausedBuild(2)).then(pausedBuild(3))
      .expect(some(2, "queued") and s.ghost.starts.get(2) == 3)

  /// A maintainer starts a failed build again, whose first result can't come back (R8, R15).
  run rerunTest =
    (s' = initial(false)).then(push).then(claim(1, 2, true)).then(heartbeat(1, true))
      .then(finish(1, "failed")).then(report(1)).then(rerun(1)).then(report(1))
      .then(check(some(2, "queued"))).then(claim(2, 2, true)).then(heartbeat(2, true))
      .then(finish(2, "passed")).then(report(1)).then(report(2))
      .expect(some(2, "passed") and some(4, "queued"))

  /// Jobs are deleted while they run (R16).
  run deletedWhileRunningTest =
    (s' = effectsMeet(initial(true))).then(claim(0, 1, true)).then(cancel).then(tick)
      .then(check(not(works(s.works.get(4))))).then(deleteProject).then(heartbeat(2, true)).then(report(3))
      .expect(not(aWork(works)) and JOBS.forall(j => some(j, "gone")))

  /// The database refuses a result for longer than the lease. It ends the job later (R9).
  run refusedResultTest =
    (s' = initial(false)).then(claim(1, 1, true)).then(heartbeat(1, true)).then(finish(1, "passed"))
      .then(refuse(true)).then(report(1)).then(tick).then(tick).then(tick).then(refuse(false)).then(reap)
      .then(check(some(1, "running"))).then(store(1, true)).then(report(1))
      .expect(some(1, "passed") and s.ghost.ends.get(1) == 1)

  /// The first runner's result arrives when another one has the job (R8).
  run lateResultTest =
    (s' = initial(false)).then(claim(1, 1, true)).then(heartbeat(1, true)).then(finish(1, "failed"))
      .then(tick).then(tick).then(reap).then(claim(2, 1, true)).then(heartbeat(2, true)).then(report(1))
      .then(check(some(1, "running"))).then(finish(2, "passed")).then(report(2)).then(report(1))
      .expect(some(1, "passed") and s.ghost.by.get(1) == 2)
}

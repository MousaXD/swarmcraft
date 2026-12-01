"""Non-production reference for excluding an unseen V1 recovery certificate.

Messages are ideal authenticated records and journal replacements are assumed
durable. This model does not implement signatures, serialization, filesystem
transactions, legacy migration, or any runtime authority. Never import it into
a daemon or use its result to clear real recovery promises.
"""
from collections import Counter
from dataclasses import dataclass, replace


class Refused(ValueError):
    pass


@dataclass(frozen=True)
class Base:
    # Abstract identity for the independently verified, exact world, accepted
    # epoch hash, next epoch/fence, checkpoint/state and original signed roster.
    context: str
    voters: tuple[int, ...]
    eligible: tuple[int, ...]

    def __post_init__(self):
        if (not self.context or not self.voters or not self.eligible
                or self.voters != tuple(sorted(set(self.voters)))
                or self.eligible != tuple(sorted(set(self.eligible)))
                or not set(self.eligible) <= set(self.voters)):
            raise Refused("invalid independently selected original roster")

    @property
    def quorum(self):
        return len(self.voters) // 2 + 1


@dataclass(frozen=True)
class Vote:
    base: Base
    voter: int
    candidate: int
    round: int
    phase: int  # Model-only distinct signing domain: old=0, reset=1.

    def __post_init__(self):
        if (self.voter not in self.base.voters or self.candidate not in self.base.eligible
                or not 0 < self.round < 2**64 or self.phase not in (0, 1)):
            raise Refused("invalid vote")


@dataclass(frozen=True)
class FrozenReport:
    base: Base
    voter: int
    # None means provably never emitted an old-phase vote, not merely a
    # missing current file. Higher rounds cannot change the old value.
    highest_old_vote: Vote | None

    def __post_init__(self):
        vote = self.highest_old_vote
        if self.voter not in self.base.voters:
            raise Refused("report from non-voter")
        if vote is not None and (vote.base != self.base or vote.voter != self.voter
                                 or vote.phase != 0):
            raise Refused("wrong report vote context")


def possible_old_support(base: Base, reports: tuple[FrozenReport, ...]) -> int:
    """Upper bound on votes an old certificate could ever contain.

    Every absent voter is allowed to support any candidate, even if the voter
    is currently unreachable, banned by an unproven roster, or presumed dead.
    Frozen voters with a historical vote count for that value across all old
    rounds; the latest round alone cannot exclude delayed earlier signatures.
    """
    seen = set()
    counts = Counter()
    for report in reports:
        if report.base != base or report.voter in seen:
            raise Refused("mixed context or duplicate voter")
        seen.add(report.voter)
        if report.highest_old_vote is not None:
            counts[report.highest_old_vote.candidate] += 1
    return len(base.voters) - len(seen) + max(counts.values(), default=0)


def exclude_old_certificate(base: Base, reports: tuple[FrozenReport, ...]) -> bool:
    return possible_old_support(base, reports) < base.quorum


def certificate(base: Base, candidate: int, round: int, phase: int,
                votes: tuple[Vote, ...], exclusion: tuple[FrozenReport, ...] | None = None) -> bool:
    """Ideal verifier: independent exclusion, exact ballot and original quorum."""
    if phase == 1:
        try:
            if exclusion is None or not exclude_old_certificate(base, exclusion):
                return False
        except Refused:
            return False
    elif exclusion is not None:
        return False
    return (candidate in base.eligible and phase in (0, 1) and 0 < round < 2**64
            and len({vote.voter for vote in votes}) == len(votes)
            and len(votes) >= base.quorum
            and all(vote.base == base and vote.candidate == candidate
                    and vote.round == round and vote.phase == phase for vote in votes))


@dataclass(frozen=True)
class Journal:
    base: Base
    voter: int
    old: Vote | None = None
    frozen: FrozenReport | None = None
    exclusion: tuple[FrozenReport, ...] | None = None
    new: Vote | None = None
    # Abstract known/staged/accepted certificate evidence: never silently
    # discard it to reopen an election. Its positive adoption is separate.
    known_certificate: bool = False

    def __post_init__(self):
        if self.voter not in self.base.voters:
            raise Refused("unknown local identity")

    def cast(self, candidate: int, round: int, phase: int):
        vote = Vote(self.base, self.voter, candidate, round, phase)
        if self.known_certificate:
            raise Refused("known certificate requires positive reconciliation")
        if phase == 0:
            if self.frozen is not None or self.exclusion is not None:
                raise Refused("old election permanently frozen")
            previous = self.old
            slot = "old"
        else:
            if self.frozen is None or self.exclusion is None:
                raise Refused("reset requires durable local freeze and verified proof")
            previous = self.new
            slot = "new"
        if previous is not None and (previous.candidate != candidate or previous.round > round):
            raise Refused("candidate or round change refused")
        # The caller obtains a vote only together with the updated journal.
        # An actual implementation must fsync that journal before sending.
        return replace(self, **{slot: vote}), vote

    def freeze(self):
        if self.known_certificate:
            raise Refused("known certificate requires positive reconciliation")
        if self.frozen is not None:
            return self, self.frozen
        report = FrozenReport(self.base, self.voter, self.old)
        return replace(self, frozen=report), report

    def reopen(self, reports: tuple[FrozenReport, ...]):
        if self.known_certificate or not exclude_old_certificate(self.base, reports):
            raise Refused("old certificate not excluded")
        # Even a voter not included in the proof must freeze its own old
        # slot before it can cast a vote in the distinct reset phase.
        frozen, local = self.freeze()
        included = [report for report in reports if report.voter == self.voter]
        if included and included != [local]:
            raise Refused("proof conflicts with exact durable local report")
        # Different sufficient sets certify the same fixed phase, not two
        # independent election namespaces. Reopening is not a second reset.
        if frozen.exclusion is not None:
            return frozen
        return replace(frozen, exclusion=tuple(sorted(reports, key=lambda report: report.voter)))

import { expect, it } from "vitest";
import { applyEvent, type Snapshot } from "./sync";

function makeSnapshot(): Snapshot {
  return {
    id: "s1",
    title: "Test",
    seq: 0,
    turns: [],
  };
}

it("tracks steering on queued turns and removes it on guided or clears on finished", () => {
  const snapshot = makeSnapshot();

  expect(
    applyEvent(snapshot, {
      seq: 1,
      kind: "queued",
      id: "t1",
      prompt: "first",
    }),
  ).toBe(true);
  expect(snapshot.turns[0].steering).toBeUndefined();

  expect(applyEvent(snapshot, { seq: 2, kind: "started", id: "t1" })).toBe(
    true,
  );
  expect(snapshot.turns[0].status).toBe("running");

  expect(
    applyEvent(snapshot, {
      seq: 3,
      kind: "queued",
      id: "s1",
      prompt: "absorbed steer",
      steering: true,
    }),
  ).toBe(true);
  expect(
    applyEvent(snapshot, {
      seq: 4,
      kind: "queued",
      id: "s2",
      prompt: "pending steer",
      steering: true,
    }),
  ).toBe(true);
  expect(
    applyEvent(snapshot, {
      seq: 5,
      kind: "queued",
      id: "q1",
      prompt: "plain queue",
    }),
  ).toBe(true);

  expect(snapshot.turns[1].steering).toBe(true);
  expect(snapshot.turns[2].steering).toBe(true);
  expect(snapshot.turns[3].steering).toBeUndefined();

  expect(
    applyEvent(snapshot, {
      seq: 6,
      kind: "guided",
      id: "t1",
      input: {
        id: "s1",
        prompt: "absorbed steer",
        at: { offset: 0, seq: 5 },
      },
    }),
  ).toBe(true);
  expect(snapshot.turns.map((turn) => turn.id)).toEqual(["t1", "s2", "q1"]);
  expect(snapshot.turns[0].guidance).toHaveLength(1);
  expect(snapshot.turns[1].steering).toBe(true);

  expect(
    applyEvent(snapshot, {
      seq: 7,
      kind: "finished",
      id: "t1",
      status: "completed",
    }),
  ).toBe(true);
  expect(snapshot.turns[0].steering).toBeUndefined();
  expect(snapshot.turns[1].status).toBe("queued");
  expect(snapshot.turns[1].steering).toBeUndefined();
  expect(snapshot.turns[2].steering).toBeUndefined();
});

it("clears steering when a queued steering turn starts directly", () => {
  const snapshot = makeSnapshot();

  expect(
    applyEvent(snapshot, {
      seq: 1,
      kind: "queued",
      id: "s1",
      prompt: "steer",
      steering: true,
    }),
  ).toBe(true);
  expect(snapshot.turns[0].steering).toBe(true);

  expect(applyEvent(snapshot, { seq: 2, kind: "started", id: "s1" })).toBe(
    true,
  );
  expect(snapshot.turns[0].status).toBe("running");
  expect(snapshot.turns[0].steering).toBeUndefined();
});

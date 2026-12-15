export type Slot = 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10;

export const SLOTS: Slot[] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];

export function slotArgs(slot: Slot | null): { slot?: number } {
  return slot === null ? {} : { slot };
}

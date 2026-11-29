// Minimal ambient declarations for Node's built-in test runner and strict assert module
// so `tsc -p tsconfig.test.json --noEmit` type-checks `test/*.test.ts` offline.

declare module "node:assert/strict" {
  interface AssertStrict {
    (value: unknown, message?: string | Error): asserts value;
    ok(value: unknown, message?: string | Error): asserts value;
    equal(actual: unknown, expected: unknown, message?: string | Error): void;
    notEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    strictEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    notStrictEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    deepEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    notDeepEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    deepStrictEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    notDeepStrictEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    match(value: string, regExp: RegExp, message?: string | Error): void;
    doesNotMatch(value: string, regExp: RegExp, message?: string | Error): void;
    throws(block: () => unknown, error?: RegExp | Function | Object | Error, message?: string | Error): void;
    doesNotThrow(block: () => unknown, message?: string | Error): void;
    rejects(block: (() => Promise<unknown>) | Promise<unknown>, error?: RegExp | Function | Object | Error, message?: string | Error): Promise<void>;
    fail(message?: string | Error): never;
  }
  const assert: AssertStrict;
  export default assert;
  export const ok: AssertStrict["ok"];
  export const equal: AssertStrict["equal"];
  export const notEqual: AssertStrict["notEqual"];
  export const strictEqual: AssertStrict["strictEqual"];
  export const notStrictEqual: AssertStrict["notStrictEqual"];
  export const deepEqual: AssertStrict["deepEqual"];
  export const notDeepEqual: AssertStrict["notDeepEqual"];
  export const deepStrictEqual: AssertStrict["deepStrictEqual"];
  export const notDeepStrictEqual: AssertStrict["notDeepStrictEqual"];
  export const match: AssertStrict["match"];
  export const doesNotMatch: AssertStrict["doesNotMatch"];
  export const throws: AssertStrict["throws"];
  export const doesNotThrow: AssertStrict["doesNotThrow"];
  export const rejects: AssertStrict["rejects"];
  export const fail: AssertStrict["fail"];
}

declare module "node:test" {
  export interface TestContext {
    readonly name: string;
    test(name: string, fn: (t: TestContext) => void | Promise<void>): Promise<void>;
  }
  export interface TestOptions {
    skip?: boolean | string;
    todo?: boolean | string;
    only?: boolean;
    timeout?: number;
  }
  export function test(name: string, fn: (t: TestContext) => void | Promise<void>): Promise<void>;
  export function test(name: string, options: TestOptions, fn: (t: TestContext) => void | Promise<void>): Promise<void>;
  export function describe(name: string, fn: () => void | Promise<void>): Promise<void>;
  export function it(name: string, fn: (t: TestContext) => void | Promise<void>): Promise<void>;
  export function before(fn: () => void | Promise<void>): void;
  export function after(fn: () => void | Promise<void>): void;
  export function beforeEach(fn: () => void | Promise<void>): void;
  export function afterEach(fn: () => void | Promise<void>): void;
}

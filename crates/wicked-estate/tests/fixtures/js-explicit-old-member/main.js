import { pick, actual as choose } from './lib/target.js';
export class Caller {
    run(input) {
        const first = this.pick(input);
        const second = this.choose(input);
        return second;
    }
}

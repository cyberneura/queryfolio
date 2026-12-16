// The skill this repository ships for agents (skills/queryfolio), built into the app so that the
// chat agent gets the version that matches the app, whether or not the user installed the skill
import skillFile from "../../../skills/queryfolio/SKILL.md?raw";
import { skillBody } from "./context";

export const QUERYFOLIO_SKILL = skillBody(skillFile);

import os
from collections.abc import AsyncIterable
from typing import Any

import httpx
from langchain.agents import create_agent
from langchain_core.messages import AIMessage
from langchain_core.tools import tool
from langchain_openai import ChatOpenAI
from langgraph.errors import GraphRecursionError


@tool
def search_wikipedia(query: str) -> str:
    """Search Wikipedia for a summary of a topic."""
    resp = httpx.get(
        f"https://en.wikipedia.org/api/rest_v1/page/summary/{query.replace(' ', '_')}",
        follow_redirects=True,
        timeout=10.0,
    )
    if resp.status_code != 200:
        return f"No Wikipedia article found for '{query}'."
    return resp.json().get("extract", "No extract available.")


SYSTEM_PROMPT = (
    "You are a research assistant. Use the search_wikipedia tool to answer questions accurately and concisely."
)

# The tool-calling loop stops after 15 rounds of tool calls, as AgentExecutor's default
# max_iterations did. Each round is a model step plus a tools step in the agent graph.
MAX_ITERATIONS = 15
RECURSION_LIMIT = 2 * MAX_ITERATIONS
STOPPED_ANSWER = "Agent stopped due to iteration limit or time limit."
NO_ANSWER = "No answer found."


class ResearchAgent:
    SUPPORTED_CONTENT_TYPES = ["text", "text/plain"]

    def __init__(self):
        llm = ChatOpenAI(
            model=os.getenv("OPENAI_MODEL", "gpt-4o"),
            api_key=os.getenv("OPENAI_API_KEY"),
            temperature=0,
        )
        self._agent = create_agent(llm, tools=[search_wikipedia], system_prompt=SYSTEM_PROMPT)

    async def stream(self, query: str, context_id: str) -> AsyncIterable[dict[str, Any]]:
        yield _progress("Researching...")
        answer = NO_ANSWER
        try:
            async for update in self._agent.astream(
                {"messages": [{"role": "user", "content": query}]},
                {"recursion_limit": RECURSION_LIMIT},
                stream_mode="updates",
            ):
                for message in _model_messages(update):
                    if message.tool_calls:
                        for _ in message.tool_calls:
                            yield _progress("Searching Wikipedia...")
                    else:
                        answer = message.text or NO_ANSWER
        except GraphRecursionError:
            answer = STOPPED_ANSWER
        yield {
            "is_task_complete": True,
            "require_user_input": False,
            "content": answer,
        }


def _progress(content: str) -> dict[str, Any]:
    return {"is_task_complete": False, "require_user_input": False, "content": content}


def _model_messages(update: dict[str, Any]) -> list[AIMessage]:
    """The AI messages a `model` step added, in order; other steps add none."""
    step = update.get("model") or {}
    return [m for m in step.get("messages", []) if isinstance(m, AIMessage)]

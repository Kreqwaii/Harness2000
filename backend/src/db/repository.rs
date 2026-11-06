use sqlx::SqlitePool;
use anyhow::Result;
use chrono::Utc;
use uuid::Uuid;

use super::models::*;

#[derive(Clone)]
pub struct Repository {
    pool: SqlitePool,
}

impl Repository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    // Provider CRUD
    pub async fn create_provider(&self, data: CreateProvider) -> Result<Provider> {
        let created_at = Utc::now().to_rfc3339();

        let provider = Provider {
            id: Uuid::new_v4().to_string(),
            name: data.name,
            base_url: data.base_url,
            api_key: data.api_key,
            created_at: created_at.clone(),
        };

        sqlx::query(
            "INSERT INTO providers (id, name, base_url, api_key, created_at) VALUES (?, ?, ?, ?, ?)"
        )
        .bind(&provider.id)
        .bind(&provider.name)
        .bind(&provider.base_url)
        .bind(&provider.api_key)
        .bind(&provider.created_at)
        .execute(&self.pool)
        .await?;

        Ok(provider)
    }

    pub async fn update_provider(&self, id: &str, data: UpdateProvider) -> Result<()> {
        sqlx::query("UPDATE providers SET name = ?, base_url = ?, api_key = ? WHERE id = ?")
            .bind(&data.name)
            .bind(&data.base_url)
            .bind(&data.api_key)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_provider(&self, id: &str) -> Result<Option<Provider>> {
        let provider = sqlx::query_as::<_, Provider>(
            "SELECT * FROM providers WHERE id = ?"
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(provider)
    }

    pub async fn list_providers(&self) -> Result<Vec<Provider>> {
        let providers = sqlx::query_as::<_, Provider>(
            "SELECT * FROM providers ORDER BY created_at DESC"
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(providers)
    }

    pub async fn delete_provider(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM providers WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    // Project CRUD
    pub async fn create_project(&self, data: CreateProject) -> Result<Project> {
        let project = Project {
            id: Uuid::new_v4().to_string(),
            name: data.name,
            memory_path: data.memory_path,
            created_at: Utc::now().to_rfc3339(),
        };

        sqlx::query(
            "INSERT INTO projects (id, name, memory_path, created_at) VALUES (?, ?, ?, ?)"
        )
        .bind(&project.id)
        .bind(&project.name)
        .bind(&project.memory_path)
        .bind(&project.created_at)
        .execute(&self.pool)
        .await?;

        Ok(project)
    }

    pub async fn get_project(&self, id: &str) -> Result<Option<Project>> {
        let project = sqlx::query_as::<_, Project>(
            "SELECT * FROM projects WHERE id = ?"
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(project)
    }

    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        let projects = sqlx::query_as::<_, Project>(
            "SELECT * FROM projects ORDER BY created_at DESC"
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(projects)
    }

    pub async fn delete_project(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    // Agent CRUD
    pub async fn create_agent(&self, data: CreateAgent) -> Result<Agent> {
        let agent = Agent {
            id: Uuid::new_v4().to_string(),
            project_id: data.project_id,
            provider_id: data.provider_id,
            model: data.model,
            reasoning: "medium".to_string(),
            name: data.name,
            status: "idle".to_string(),
            tools_mode: "standard".to_string(),
            created_at: Utc::now().to_rfc3339(),
        };

        sqlx::query(
            "INSERT INTO agents (id, project_id, provider_id, model, name, status, tools_mode, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&agent.id)
        .bind(&agent.project_id)
        .bind(&agent.provider_id)
        .bind(&agent.model)
        .bind(&agent.name)
        .bind(&agent.status)
        .bind(&agent.tools_mode)
        .bind(&agent.created_at)
        .execute(&self.pool)
        .await?;

        Ok(agent)
    }

    pub async fn get_agent(&self, id: &str) -> Result<Option<Agent>> {
        let agent = sqlx::query_as::<_, Agent>(
            "SELECT * FROM agents WHERE id = ?"
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(agent)
    }

    pub async fn list_agents(&self, project_id: Option<&str>) -> Result<Vec<Agent>> {
        let agents = if let Some(proj_id) = project_id {
            sqlx::query_as::<_, Agent>(
                "SELECT * FROM agents WHERE project_id = ? ORDER BY created_at DESC"
            )
            .bind(proj_id)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as::<_, Agent>(
                "SELECT * FROM agents ORDER BY created_at DESC"
            )
            .fetch_all(&self.pool)
            .await?
        };

        Ok(agents)
    }

    pub async fn update_agent_status(&self, id: &str, status: &str) -> Result<()> {
        sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    pub async fn update_agent_name(&self, agent_id: &str, name: &str) -> Result<()> {
        sqlx::query("UPDATE agents SET name = ? WHERE id = ?")
            .bind(name)
            .bind(agent_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn update_agent_config(&self, id: &str, data: &UpdateAgentConfig) -> Result<()> {
        if let Some(model) = &data.model {
            sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
                .bind(model)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        if let Some(reasoning) = &data.reasoning {
            sqlx::query("UPDATE agents SET reasoning = ? WHERE id = ?")
                .bind(reasoning)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        // A chat's project can only be set while the conversation is still empty
        // (the API layer checks this); afterwards it stays fixed.
        if let Some(project_id) = &data.project_id {
            sqlx::query("UPDATE agents SET project_id = ? WHERE id = ?")
                .bind(project_id)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        if let Some(tools_mode) = &data.tools_mode {
            sqlx::query("UPDATE agents SET tools_mode = ? WHERE id = ?")
                .bind(tools_mode)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    // Provider models
    pub async fn set_provider_models(&self, provider_id: &str, models: &[String]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM provider_models WHERE provider_id = ?")
            .bind(provider_id)
            .execute(&mut *tx)
            .await?;
        for model_id in models {
            sqlx::query("INSERT OR IGNORE INTO provider_models (provider_id, model_id) VALUES (?, ?)")
                .bind(provider_id)
                .bind(model_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn list_provider_models(&self, provider_id: &str) -> Result<Vec<String>> {
        let rows: Vec<ProviderModel> = sqlx::query_as::<_, ProviderModel>(
            "SELECT model_id FROM provider_models WHERE provider_id = ? ORDER BY model_id ASC",
        )
        .bind(provider_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|m| m.model_id).collect())
    }

    pub async fn delete_agent(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM agents WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    // Message CRUD
    pub async fn create_message(&self, data: CreateMessage) -> Result<Message> {
        let message = Message {
            id: Uuid::new_v4().to_string(),
            agent_id: data.agent_id,
            role: data.role,
            content: data.content,
            thinking: data.thinking,
            tool_calls: data.tool_calls,
            timestamp: Utc::now().to_rfc3339(),
        };

        sqlx::query(
            "INSERT INTO messages (id, agent_id, role, content, thinking, tool_calls, timestamp) 
             VALUES (?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&message.id)
        .bind(&message.agent_id)
        .bind(&message.role)
        .bind(&message.content)
        .bind(&message.thinking)
        .bind(&message.tool_calls)
        .bind(&message.timestamp)
        .execute(&self.pool)
        .await?;

        Ok(message)
    }

    pub async fn get_conversation(&self, agent_id: &str) -> Result<Vec<Message>> {
        let messages = sqlx::query_as::<_, Message>(
            "SELECT * FROM messages WHERE agent_id = ? ORDER BY timestamp ASC"
        )
        .bind(agent_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(messages)
    }

    pub async fn delete_conversation(&self, agent_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM messages WHERE agent_id = ?")
            .bind(agent_id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    /// Rewind: delete the target message AND everything after it (Antigravity-style:
    /// the user's message is removed from history and returned for editing in the input box).
    /// Only user messages can be rewound. Returns the deleted user message content.
    pub async fn rewind_conversation(
        &self,
        agent_id: &str,
        message_id: &str,
    ) -> Result<String> {
        let target: Option<(String, String)> = sqlx::query_as(
            "SELECT timestamp, content FROM messages WHERE id = ? AND agent_id = ? AND role = 'user'",
        )
        .bind(message_id)
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?;

        let (target_ts, content) = target
            .ok_or_else(|| anyhow::anyhow!("User message not found: {}", message_id))?;

        sqlx::query("DELETE FROM messages WHERE agent_id = ? AND timestamp >= ?")
            .bind(agent_id)
            .bind(target_ts)
            .execute(&self.pool)
            .await?;

        Ok(content)
    }

    // Layout CRUD
    pub async fn save_layout(&self, name: String, config_json: String) -> Result<Layout> {
        let layout = Layout {
            id: Uuid::new_v4().to_string(),
            name,
            config_json,
            created_at: Utc::now().to_rfc3339(),
        };

        sqlx::query(
            "INSERT INTO layouts (id, name, config_json, created_at) VALUES (?, ?, ?, ?)"
        )
        .bind(&layout.id)
        .bind(&layout.name)
        .bind(&layout.config_json)
        .bind(&layout.created_at)
        .execute(&self.pool)
        .await?;

        Ok(layout)
    }

    pub async fn get_layout(&self, id: &str) -> Result<Option<Layout>> {
        let layout = sqlx::query_as::<_, Layout>(
            "SELECT * FROM layouts WHERE id = ?"
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(layout)
    }

    pub async fn list_layouts(&self) -> Result<Vec<Layout>> {
        let layouts = sqlx::query_as::<_, Layout>(
            "SELECT * FROM layouts ORDER BY created_at DESC"
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(layouts)
    }

    pub async fn delete_layout(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM layouts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }
}

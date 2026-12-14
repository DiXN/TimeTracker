use std::error::Error;

use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, ModelTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use serde_json::Value;
use log::{error, info};

use crate::entities::{apps, checkpoints, process_aliases, timeline};
use crate::seaorm_client::SeaORMClient;

pub fn model_to_json_with_context<T: serde::Serialize>(model: T, context: &str) -> Value {
    serde_json::to_value(model).unwrap_or_else(|e| {
        error!("Failed to serialize {}: {}", context, e);
        Value::Null
    })
}

pub async fn update_app(
    client: &SeaORMClient,
    app_id: i32,
    update: &crate::structs::AppUpdate,
) -> Result<Value, Box<dyn Error>> {
    let app = apps::Entity::find_by_id(app_id)
        .one(&*client.connection)
        .await?
        .ok_or_else(|| format!("App {} not found", app_id))?;

    let mut active: apps::ActiveModel = app.into();
    if let Some(product_name) = &update.product_name {
        active.product_name = ActiveValue::Set(Some(product_name.clone()));
    }
    if let Some(duration) = update.duration {
        active.duration = ActiveValue::Set(Some(duration.max(0)));
    }
    if let Some(launches) = update.launches {
        active.launches = ActiveValue::Set(Some(launches.max(0)));
    }
    if let Some(longest_session) = update.longest_session {
        active.longest_session = ActiveValue::Set(Some(longest_session.max(0)));
    }
    if let Some(longest_session_on) = update.longest_session_on {
        active.longest_session_on = ActiveValue::Set(Some(longest_session_on));
    }
    active.update(&*client.connection).await?;
    info!("App updated: {}", app_id);

    Ok(serde_json::json!({"success": "App updated successfully"}))
}

pub async fn set_timeline_duration(
    client: &SeaORMClient,
    app_id: i32,
    date: chrono::NaiveDate,
    duration: i32,
) -> Result<Value, Box<dyn Error>> {
    let duration = duration.max(0);
    let txn = client.connection.begin().await?;

    let app = apps::Entity::find_by_id(app_id)
        .one(&txn)
        .await?
        .ok_or_else(|| format!("App {} not found", app_id))?;

    let entry = timeline::Entity::find()
        .filter(timeline::Column::AppId.eq(app_id))
        .filter(timeline::Column::Date.eq(date))
        .one(&txn)
        .await?;
    let previous = entry.as_ref().and_then(|e| e.duration).unwrap_or(0);

    match entry {
        Some(entry) if duration == 0 => {
            entry.delete(&txn).await?;
        }
        Some(entry) => {
            let mut active: timeline::ActiveModel = entry.into();
            active.duration = ActiveValue::Set(Some(duration));
            active.update(&txn).await?;
        }
        None if duration > 0 => {
            let next_id = timeline::Entity::find()
                .select_only()
                .column_as(timeline::Column::Id.max(), "max_id")
                .into_tuple::<Option<i32>>()
                .one(&txn)
                .await?
                .flatten()
                .map_or(1, |id| id + 1);

            timeline::Entity::insert(timeline::ActiveModel {
                id: ActiveValue::Set(next_id),
                date: ActiveValue::Set(date),
                duration: ActiveValue::Set(Some(duration)),
                app_id: ActiveValue::Set(app_id),
                checkpoint_id: ActiveValue::Set(None),
            })
            .exec(&txn)
            .await?;
        }
        None => {}
    }

    let total = (app.duration.unwrap_or(0) + duration - previous).max(0);
    let mut app_active: apps::ActiveModel = app.into();
    app_active.duration = ActiveValue::Set(Some(total));
    app_active.update(&txn).await?;

    txn.commit().await?;
    info!("Timeline for app {} on {} set to {}", app_id, date, duration);

    Ok(serde_json::json!({"success": "Timeline updated successfully"}))
}

// Checkpoint queries
pub async fn create_checkpoint(
    client: &SeaORMClient,
    name: &str,
    description: Option<&str>,
    valid_from: Option<chrono::NaiveDateTime>,
    color: Option<&str>,
    app_id: i32,
) -> Result<Value, Box<dyn Error>> {
    // Create the active model
    let now = chrono::Local::now().naive_local();
    let checkpoint = checkpoints::ActiveModel {
        id: ActiveValue::NotSet, // Let the database auto-generate the ID
        name: ActiveValue::Set(name.to_owned()),
        description: ActiveValue::Set(description.map(|s| s.to_owned())),
        created_at: ActiveValue::Set(Some(now)),
        valid_from: ActiveValue::Set(Some(valid_from.unwrap_or(now))),
        color: ActiveValue::Set(Some(color.unwrap_or("#2196F3").to_owned())),
        app_id: ActiveValue::Set(app_id),
        is_active: ActiveValue::Set(Some(false)),
        duration: ActiveValue::Set(None),
        sessions_count: ActiveValue::Set(None),
        last_updated: ActiveValue::Set(Some(now)), // Set last_updated when creating
        activated_at: ActiveValue::Set(None),
    };

    // Insert into database
    checkpoints::Entity::insert(checkpoint)
        .exec(&*client.connection)
        .await?;
    info!("Checkpoint created for app_id {}: {}", app_id, name);

    Ok(serde_json::json!({"success": "Checkpoint created successfully"}))
}

pub async fn set_checkpoint_active(
    client: &SeaORMClient,
    checkpoint_id: i32,
    is_active: bool,
) -> Result<Value, Box<dyn Error>> {
    let mut checkpoint: checkpoints::ActiveModel = checkpoints::Entity::find_by_id(checkpoint_id)
        .one(&*client.connection)
        .await?
        .ok_or("Checkpoint not found")?
        .into();

    let app_id = checkpoint.app_id.clone().unwrap();

    if is_active {
        let now = chrono::Local::now().naive_local();

        let active_checkpoints = checkpoints::Entity::find()
            .filter(checkpoints::Column::AppId.eq(app_id))
            .filter(checkpoints::Column::IsActive.eq(true))
            .filter(checkpoints::Column::Id.ne(checkpoint_id))
            .all(&*client.connection)
            .await?;

        for active_checkpoint in active_checkpoints {
            let mut active_checkpoint_model: checkpoints::ActiveModel = active_checkpoint.into();
            active_checkpoint_model.is_active = ActiveValue::Set(Some(false));
            active_checkpoint_model.activated_at = ActiveValue::Set(None);
            active_checkpoint_model.last_updated = ActiveValue::Set(Some(now));
            active_checkpoint_model.update(&*client.connection).await?;
        }
    }

    let now = chrono::Local::now().naive_local();
    checkpoint.is_active = ActiveValue::Set(Some(is_active));
    checkpoint.activated_at = ActiveValue::Set(is_active.then_some(now));
    checkpoint.last_updated = ActiveValue::Set(Some(now));
    checkpoint.update(&*client.connection).await?;
    info!("Checkpoint {} set active={} for app_id={}", checkpoint_id, is_active, app_id);

    Ok(serde_json::json!({"success": "Checkpoint status updated successfully"}))
}

pub async fn delete_checkpoint(
    client: &SeaORMClient,
    checkpoint_id: i32,
) -> Result<Value, Box<dyn Error>> {
    checkpoints::Entity::delete_by_id(checkpoint_id)
        .exec(&*client.connection)
        .await?;
    info!("Checkpoint deleted: {}", checkpoint_id);

    Ok(serde_json::json!({"success": "Checkpoint deleted successfully"}))
}

pub async fn get_all_checkpoints(client: &SeaORMClient) -> Result<Value, Box<dyn Error>> {
    let checkpoints: Vec<checkpoints::Model> = checkpoints::Entity::find()
        .order_by_desc(checkpoints::Column::Id)
        .all(&*client.connection)
        .await?;

    let json_values = checkpoints
        .into_iter()
        .map(|checkpoint| model_to_json_with_context(checkpoint, "checkpoint"))
        .collect::<Vec<Value>>();

    Ok(Value::Array(json_values))
}

pub async fn get_checkpoints_for_app(
    client: &SeaORMClient,
    app_id: i32,
) -> Result<Value, Box<dyn Error>> {
    let checkpoints: Vec<checkpoints::Model> = checkpoints::Entity::find()
        .filter(checkpoints::Column::AppId.eq(app_id))
        .order_by_desc(checkpoints::Column::Id)
        .all(&*client.connection)
        .await?;

    let json_values = checkpoints
        .into_iter()
        .map(|checkpoint| model_to_json_with_context(checkpoint, "checkpoint"))
        .collect::<Vec<Value>>();

    Ok(Value::Array(json_values))
}

pub async fn get_active_checkpoints(client: &SeaORMClient) -> Result<Value, Box<dyn Error>> {
    let checkpoints = checkpoints::Entity::find()
        .filter(checkpoints::Column::IsActive.eq(true))
        .order_by_desc(checkpoints::Column::Id)
        .all(&*client.connection)
        .await?;

    let json_values = checkpoints
        .into_iter()
        .map(|checkpoint| model_to_json_with_context(checkpoint, "checkpoint"))
        .collect::<Vec<Value>>();

    Ok(Value::Array(json_values))
}

pub async fn get_active_checkpoints_for_app(
    client: &SeaORMClient,
    app_id: i32,
) -> Result<Value, Box<dyn Error>> {
    let checkpoints = checkpoints::Entity::find()
        .filter(checkpoints::Column::AppId.eq(app_id))
        .filter(checkpoints::Column::IsActive.eq(true))
        .order_by_desc(checkpoints::Column::Id)
        .all(&*client.connection)
        .await?;

    let json_values = checkpoints
        .into_iter()
        .map(|checkpoint| model_to_json_with_context(checkpoint, "checkpoint"))
        .collect::<Vec<Value>>();

    Ok(Value::Array(json_values))
}

// Other utility functions
pub async fn get_session_count_for_app(
    client: &SeaORMClient,
    app_id: i32,
) -> Result<i32, Box<dyn Error>> {
    let count = timeline::Entity::find()
        .filter(timeline::Column::AppId.eq(app_id))
        .count(&*client.connection)
        .await?;

    Ok(count as i32)
}

pub async fn get_all_app_ids(client: &SeaORMClient) -> Result<Vec<i32>, Box<dyn Error>> {
    let app_ids: Vec<i32> = apps::Entity::find()
        .order_by(apps::Column::Id, sea_orm::Order::Asc)
        .select_only()
        .column(apps::Column::Id)
        .into_tuple()
        .all(&*client.connection)
        .await?;

    Ok(app_ids)
}

pub async fn get_checkpoint_durations_by_ids(
    client: &SeaORMClient,
    checkpoint_ids: &[i32],
) -> Result<Value, Box<dyn Error>> {
    if checkpoint_ids.is_empty() {
        return Ok(Value::Array(vec![]));
    }

    let checkpoints: Vec<checkpoints::Model> = checkpoints::Entity::find()
        .filter(checkpoints::Column::Id.is_in(checkpoint_ids.to_vec()))
        .order_by_desc(checkpoints::Column::LastUpdated)
        .all(&*client.connection)
        .await?;

    let json_values = checkpoints
        .into_iter()
        .map(|checkpoint| model_to_json_with_context(checkpoint, "checkpoint"))
        .collect::<Vec<Value>>();

    Ok(Value::Array(json_values))
}

pub async fn get_timeline_with_checkpoints(client: &SeaORMClient) -> Result<Value, Box<dyn Error>> {
    let timeline_entries: Vec<(timeline::Model, Option<checkpoints::Model>)> =
        timeline::Entity::find()
            .order_by_desc(timeline::Column::Date)
            .find_also_related(checkpoints::Entity)
            .all(&*client.connection)
            .await?;

    let json_values = timeline_entries
        .into_iter()
        .map(|(timeline, checkpoint)| {
            let mut timeline_json = serde_json::to_value(&timeline).unwrap_or(Value::Null);
            if let (Some(obj), Some(checkpoint_model)) =
                (timeline_json.as_object_mut(), checkpoint)
            {
                obj.insert(
                    "checkpoint".to_string(),
                    model_to_json_with_context(checkpoint_model, "checkpoint"),
                );
            }
            timeline_json
        })
        .collect::<Vec<Value>>();

    Ok(Value::Array(json_values))
}

// Process aliases queries
pub async fn get_process_aliases_for_app(
    client: &SeaORMClient,
    app_id: i32,
) -> Result<Vec<String>, Box<dyn Error>> {
    let aliases: Vec<String> = process_aliases::Entity::find()
        .filter(process_aliases::Column::AppId.eq(app_id))
        .select_only()
        .column(process_aliases::Column::ProcessName)
        .into_tuple()
        .all(&*client.connection)
        .await?;

    Ok(aliases)
}

pub async fn get_all_process_aliases(
    client: &SeaORMClient,
) -> Result<std::collections::HashMap<String, i32>, Box<dyn Error>> {
    let aliases: Vec<(String, i32)> = process_aliases::Entity::find()
        .select_only()
        .column(process_aliases::Column::ProcessName)
        .column(process_aliases::Column::AppId)
        .into_tuple()
        .all(&*client.connection)
        .await?;

    let mut map = std::collections::HashMap::new();
    for (process_name, app_id) in aliases {
        map.insert(process_name, app_id);
    }

    Ok(map)
}

pub async fn add_process_alias(
    client: &SeaORMClient,
    process_name: &str,
    app_id: i32,
) -> Result<Value, Box<dyn Error>> {
    let alias = process_aliases::ActiveModel {
        id: ActiveValue::NotSet,
        process_name: ActiveValue::Set(process_name.to_owned()),
        app_id: ActiveValue::Set(app_id),
    };

    process_aliases::Entity::insert(alias)
        .exec(&*client.connection)
        .await?;

    Ok(serde_json::json!({"success": "Process alias added successfully"}))
}

pub async fn remove_process_alias(
    client: &SeaORMClient,
    process_name: &str,
    app_id: i32,
) -> Result<Value, Box<dyn Error>> {
    process_aliases::Entity::delete_many()
        .filter(process_aliases::Column::ProcessName.eq(process_name))
        .filter(process_aliases::Column::AppId.eq(app_id))
        .exec(&*client.connection)
        .await?;

    Ok(serde_json::json!({"success": "Process alias removed successfully"}))
}

pub async fn get_process_aliases_by_app_names(
    client: &SeaORMClient,
    app_names: &[String],
) -> Result<std::collections::HashMap<String, Vec<String>>, Box<dyn Error>> {
    let mut aliases_map = std::collections::HashMap::new();

    for app_name in app_names {
        let app = apps::Entity::find()
            .filter(apps::Column::Name.eq(app_name))
            .one(&*client.connection)
            .await?;

        if let Some(app_model) = app {
            let aliases: Vec<String> = process_aliases::Entity::find()
                .filter(process_aliases::Column::AppId.eq(app_model.id))
                .select_only()
                .column(process_aliases::Column::ProcessName)
                .into_tuple()
                .all(&*client.connection)
                .await?;

            if !aliases.is_empty() {
                aliases_map.insert(app_name.clone(), aliases);
            }
        }
    }

    Ok(aliases_map)
}
